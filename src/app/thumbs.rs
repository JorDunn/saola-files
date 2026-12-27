//! Thumbnails (Stage 11): the cache/concurrency constants, dispatching
//! background generation for viewport-visible rows, and folding a
//! finished generation back into the shared cache.

use std::collections::HashSet;
use std::time::Duration;

use iced::Task;

use core::thumbs::{FileStamp, Thumbnail};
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

/// The version of a candidate's file that a listing reported.
fn stamp_of(candidate: &ui::dirview::ThumbCandidate) -> FileStamp {
    FileStamp {
        modified: candidate.modified,
        bytes: candidate.size_bytes,
    }
}

/// How long a file is held back after its first discarded thumbnail. Each
/// further one doubles it, up to [`MAX_HOLD`].
pub(super) const FIRST_HOLD: Duration = Duration::from_millis(500);
/// The longest hold. The final picture can lag behind the last write by
/// more: when that write lands during a decode, by the rest of that decode,
/// a hold of up to this long, another decode, and any wait for a slot.
pub(super) const MAX_HOLD: Duration = Duration::from_secs(4);
/// How many discards of one and the same version end the attempts. A file
/// being written has a new version each time, so only a listing that cannot
/// be brought to agree with the disk gets here; it must not retry for ever.
const SAME_VERSION_LIMIT: u8 = 3;

/// A file whose last thumbnail was discarded because it was changing.
pub(super) struct Hold {
    /// The delay last used.
    delay: Duration,
    /// The serial of the one timer running for this file, if any. While it
    /// runs, no generation starts for the file.
    timer: Option<u64>,
    /// The version last discarded, and how many times in a row.
    version: FileStamp,
    repeats: u8,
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
    /// `Message::ThumbnailReady` lands, so a file never has two generations
    /// running. A second batch naming the same version adds nothing; one
    /// naming a newer version (the file changed meanwhile) waits in the
    /// queue, so the last change wins. File events drive this; only a file
    /// that changed while it was read waits on a delay ([`Self::hold_back`]).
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

    /// A file off screen whose delay is over starts afresh: a change much
    /// later must not start at the delay it had reached. One whose delay
    /// still runs keeps it, as its end is what reads the file again.
    ///
    /// Asks the view what is on screen, because a view that shows no file
    /// that could have a picture asks for nothing.
    pub(super) fn forget_idle_holds(&mut self) {
        if self.thumb_held.values().all(|hold| hold.timer.is_some()) {
            return;
        }
        let Some(view) = self.focused_view() else {
            return;
        };
        let on_screen: HashSet<Location> = view
            .thumbnail_candidates()
            .into_iter()
            .map(|candidate| candidate.location)
            .collect();
        let inflight = &self.thumb_inflight;
        self.thumb_held.retain(|location, hold| {
            hold.timer.is_some() || inflight.contains_key(location) || on_screen.contains(location)
        });
    }

    /// Drops everything still waiting for a folder the view has left.
    pub(super) fn forget_left_folder(&mut self) {
        let folder = self.focused_view().map(|view| view.location().clone());
        if folder != self.thumb_folder {
            self.thumb_queue.clear();
            self.thumb_awaiting_sniff.clear();
            self.thumb_turns.clear();
            self.thumb_held.clear();
            self.thumb_folder = folder;
        }
    }

    /// Adds `candidates` to the back of the queue and starts what fits.
    fn queue_thumbnails(&mut self, candidates: Vec<ui::dirview::ThumbCandidate>) -> Task<Message> {
        if !self.thumbnails_enabled {
            return Task::none();
        }
        let max_mb = self.thumbnail_max_mb;
        // Passes, deliberately: each needs `self` differently (the first
        // forgets stale marks, the loop below fills `thumb_queue`), so the
        // results are collected in between.
        let wanted: Vec<ui::dirview::ThumbCandidate> = candidates
            .into_iter()
            .filter(|candidate| self.wants_thumbnail(candidate, max_mb))
            .collect();
        let filtered: Vec<(ui::dirview::ThumbCandidate, String)> = wanted
            .into_iter()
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
                // A finished sniff appends to a batch that may hold it.
                self.thumb_queue
                    .retain(|(queued, _)| queued.location != candidate.location);
                self.thumb_queue.push_back((candidate, mimetype));
            } else if should_park(
                &self.mime_db,
                &candidate,
                has_local_path,
                self.thumb_awaiting_sniff.len(),
            ) {
                self.thumb_awaiting_sniff
                    .insert(candidate.location.clone(), candidate);
            } else {
                // No longer a picture.
                self.thumb_cache.remove(&candidate.location);
            }
        }
        self.start_thumbnails()
    }

    /// Whether a generation is owed for this version of the file.
    fn wants_thumbnail(&mut self, candidate: &ui::dirview::ThumbCandidate, max_mb: u64) -> bool {
        let location = &candidate.location;
        let stamp = stamp_of(candidate);
        if core::thumbs::exceeds_max_size(candidate.size_bytes, max_mb) {
            // It may have grown past the cap since its picture was made.
            self.thumb_cache.remove(location);
            return false;
        }
        match self.thumb_failed.get(location) {
            Some(failed) if *failed == stamp => return false,
            // Another version: the mark has had its use.
            Some(_) => {
                self.thumb_failed.remove(location);
            }
            None => {}
        }
        self.thumb_cache.get_for(location, stamp).is_none()
            && self.thumb_inflight.get(location) != Some(&stamp)
    }

    /// Starts queued generations until `THUMB_MAX_CONCURRENT` are running.
    fn start_thumbnails(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        while self.thumb_inflight.len() < THUMB_MAX_CONCURRENT {
            // Not a file being made or held back: a newer version of it
            // keeps its place. Of the rest, the one whose last turn is the
            // longest ago, those without a turn first (in view order), so
            // files that keep changing cannot starve the others.
            let next = self
                .thumb_queue
                .iter()
                .enumerate()
                .filter(|(_, (c, _))| {
                    !self.thumb_inflight.contains_key(&c.location)
                        && self
                            .thumb_held
                            .get(&c.location)
                            .is_none_or(|hold| hold.timer.is_none())
                })
                .min_by_key(|(_, (c, _))| self.thumb_turns.get(&c.location).copied())
                .map(|(i, _)| i);
            let Some((candidate, mimetype)) = next.and_then(|i| self.thumb_queue.remove(i)) else {
                break;
            };
            self.thumb_serial += 1;
            self.thumb_turns
                .insert(candidate.location.clone(), self.thumb_serial);
            let stamp = stamp_of(&candidate);
            self.thumb_inflight
                .insert(candidate.location.clone(), stamp);
            let request = core::thumbs::ThumbRequest {
                location: candidate.location.clone(),
                mimetype,
                stamp,
                size: core::thumbs::ThumbSize::for_pixels(THUMB_REQUEST_PIXELS),
            };
            let registry = self.thumb_registry.clone();
            let semaphore = self.thumb_semaphore.clone();
            let cache_root = self.thumb_cache_root.clone();
            let location = candidate.location;
            tasks.push(Task::perform(
                core::thumbs::thumbnail_for(registry, semaphore, cache_root, request),
                move |made| Message::ThumbnailReady(location.clone(), stamp, made),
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
        stamp: FileStamp,
        made: Thumbnail,
    ) -> Task<Message> {
        self.thumb_inflight.remove(&location);
        match made {
            Thumbnail::Ready(handle) => {
                self.thumb_cache.insert(location.clone(), stamp, handle);
                self.thumb_failed.remove(&location);
                self.thumb_held.remove(&location);
            }
            Thumbnail::Failed => {
                // With a newer version waiting, its result decides what is
                // shown; dropping the picture now would only flicker.
                let newer_waits = self.thumb_queue.iter().any(|(c, _)| c.location == location)
                    || self.thumb_awaiting_sniff.contains_key(&location);
                if !newer_waits {
                    self.thumb_cache.remove(&location);
                }
                self.thumb_held.remove(&location);
                self.thumb_failed.insert(location, stamp);
            }
            // The old picture stays, and the file waits before its next turn.
            Thumbnail::Changed => {
                let hold = self.hold_back(location, stamp);
                return Task::batch([hold, self.start_thumbnails()]);
            }
        }
        self.start_thumbnails()
    }

    /// Holds `location` back after a discarded thumbnail: decoding it again
    /// at once would mostly be discarded too while it is being written.
    ///
    /// **The one exception to "nothing ticks"** (AGENTS.md: signal, never
    /// poll). It is a single-shot delay, started only by a discarded result,
    /// at most one per file, never re-armed by itself, and a file that is
    /// not changing never gets one. No file event can stand in for it: the
    /// thing to wait for is the absence of events. When it ends, the view is
    /// asked to read the file again, so the last write wins even if its event
    /// was lost (a write while the folder was being listed).
    fn hold_back(&mut self, location: Location, version: FileStamp) -> Task<Message> {
        let previous = self.thumb_held.get(&location);
        let delay = previous.map_or(FIRST_HOLD, |hold| (hold.delay * 2).min(MAX_HOLD));
        let repeats = previous
            .filter(|hold| hold.version == version)
            .map_or(1, |hold| hold.repeats.saturating_add(1));
        if repeats >= SAME_VERSION_LIMIT {
            self.thumb_held.remove(&location);
            self.thumb_failed.insert(location, version);
            return Task::none();
        }
        self.thumb_serial += 1;
        let serial = self.thumb_serial;
        self.thumb_held.insert(
            location.clone(),
            Hold {
                delay,
                timer: Some(serial),
                version,
                repeats,
            },
        );
        // The sleep is made inside the `async` block because it needs the
        // running runtime, which `update` does not have.
        Task::perform(async move { tokio::time::sleep(delay).await }, move |()| {
            Message::ThumbnailHoldOver(location.clone(), serial)
        })
    }

    /// `Message::ThumbnailHoldOver`: starts what is queued, the file's newer
    /// version included, and has the view read the file again, which asks
    /// for thumbnails as after any file event. The view does the reading so
    /// that it cannot cross another read of the same file.
    pub(super) fn handle_thumbnail_hold_over(
        &mut self,
        location: Location,
        serial: u64,
    ) -> Task<Message> {
        // A timer of a folder left since, or an older one, means nothing.
        match self.thumb_held.get_mut(&location) {
            Some(hold) if hold.timer == Some(serial) => hold.timer = None,
            _ => return Task::none(),
        }
        let Some(name) = location.path.file_name() else {
            return Task::none();
        };
        let read = ui::dirview::Message::ReadDetails(vec![name.to_owned()]);
        let read = self.update_view(self.focused, read);
        Task::batch([read, self.start_thumbnails()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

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
    use std::time::{Duration, SystemTime};

    use iced::keyboard::{Modifiers, key::Named};
    use iced::{Event, Point, mouse};
    use skidbladnir::config::SortKey;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::{DirEvent, Location};
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview;
    use skidbladnir::{cli, config, core};

    use super::App;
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
            .keys()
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
        let done = screen.app.thumb_inflight.keys().next().cloned();
        let done = done.expect("a generation running");
        let next = screen
            .app
            .thumb_queue
            .front()
            .map(|(c, _)| c.location.clone());
        let next = next.expect("something waiting");
        let stamp = super::FileStamp {
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            bytes: 1,
        };
        let _ = screen
            .app
            .handle_thumbnail_ready(done, stamp, super::Thumbnail::Failed);
        assert!(screen.app.thumb_inflight.contains_key(&next));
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

/// A file that changes while its thumbnail is being made. The files are real
/// and in a temporary directory; a thumbnail is held back by not running
/// the task that makes it until the test says so.
#[cfg(test)]
mod changing_file_tests {
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use iced::Task;
    use iced::futures::StreamExt;
    use iced_test::runtime::{Action, task};
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::{DirEvent, Location};
    use skidbladnir::ui::dirview;
    use skidbladnir::{cli, config, core};

    use super::{App, FIRST_HOLD, FileStamp, Message, THUMB_MAX_CONCURRENT, Thumbnail};
    use crate::app::directory_message;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "skidbladnir-changing-{}-{label}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("a temporary directory");
            Scratch(path)
        }

        /// Writes a plain picture `name`, `side` pixels square, dated `secs`.
        fn picture(&self, name: &str, side: u32, secs: u64) -> FileEntry {
            let path = self.0.join(name);
            image::RgbaImage::from_pixel(side, side, image::Rgba([200, 100, 50, 255]))
                .save(&path)
                .expect("a picture");
            self.dated(name, secs)
        }

        /// A picture named `plain`, with no extension.
        fn untyped(&self, side: u32, secs: u64) -> FileEntry {
            image::RgbaImage::from_pixel(side, side, image::Rgba([1, 2, 3, 255]))
                .save_with_format(self.0.join("plain"), image::ImageFormat::Png)
                .expect("a picture");
            self.dated("plain", secs)
        }

        /// Dates `name` and describes it as a listing would.
        fn dated(&self, name: &str, secs: u64) -> FileEntry {
            let path = self.0.join(name);
            let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(modified))
                .expect("a date");
            FileEntry {
                name: name.into(),
                kind: EntryKind::File,
                size: std::fs::metadata(&path).expect("metadata").len(),
                modified: Some(modified),
                is_symlink: false,
                mode: None,
            }
        }
    }

    fn app(scratch: &Scratch) -> App {
        let mut app = App::new(
            config::Config::parse("").expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        app.thumb_cache_root = Some(scratch.0.join("cache"));
        let id = app.focused;
        let dir = Location::local(&scratch.0);
        let _ = app.update(directory_message((
            id,
            dirview::Message::TargetResolved(dir, None, Ok(Vec::new())),
        )));
        app
    }

    /// The watcher reporting `entry`; what the app then asks for is returned.
    fn watched(app: &mut App, entry: &FileEntry) -> Task<Message> {
        let id = app.focused;
        let dir = app.focused_view().expect("a view").location().clone();
        let found = vec![(entry.name.clone(), Some(entry.clone()))];
        app.update(directory_message((
            id,
            dirview::Message::WatchRefreshed(dir, found),
        )))
    }

    fn send(app: &mut App, message: dirview::Message) -> Task<Message> {
        let id = app.focused;
        app.update(directory_message((id, message)))
    }

    /// The end of a delay, and the read of the file that follows it. No
    /// thumbnail is heard of.
    async fn hold_over(app: &mut App, location: &Location, serial: u64) {
        let task = app.update(Message::ThumbnailHoldOver(location.clone(), serial));
        for message in results(task).await {
            if !matches!(message, Message::ThumbnailReady(..)) {
                app.update(message).unrun();
            }
        }
    }

    fn removed(name: &str) -> DirEvent {
        DirEvent::Removed(name.into())
    }

    /// Makes a task's ending explicit: it is never run.
    trait Unrun {
        fn unrun(self);
    }

    impl Unrun for Task<Message> {
        fn unrun(self) {}
    }

    /// Runs `task` and returns what it says, without handing that to the app.
    async fn results(task: Task<Message>) -> Vec<Message> {
        let mut messages = Vec::new();
        if let Some(mut stream) = task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let Action::Output(message) = action {
                    messages.push(message);
                }
            }
        }
        messages
    }

    /// Runs `task`, and everything that follows from it, to the end.
    async fn finish(app: &mut App, task: Task<Message>) {
        let mut tasks = vec![task];
        while let Some(next) = tasks.pop() {
            let Some(mut stream) = task::into_stream(next) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let Action::Output(message) = action {
                    tasks.push(app.update(message));
                }
            }
        }
    }

    #[tokio::test]
    async fn a_file_rewritten_while_its_thumbnail_is_made_gets_a_new_one() {
        let scratch = Scratch::new("rewritten");
        let mut app = app(&scratch);
        let old = scratch.picture("a.png", 8, 1000);
        let held = watched(&mut app, &old);

        let new = scratch.picture("a.png", 16, 2000);
        let while_held = watched(&mut app, &new);
        finish(&mut app, while_held).await;
        finish(&mut app, held).await;

        assert!(
            app.thumb_cache
                .get_for(&at(&scratch), stamp(&new))
                .is_some()
        );
        assert!(app.thumb_inflight.is_empty() && app.thumb_queue.is_empty());
    }

    fn at(scratch: &Scratch) -> Location {
        Location::local(scratch.0.join("a.png"))
    }

    fn stamp(entry: &FileEntry) -> FileStamp {
        FileStamp {
            modified: entry.modified.expect("dated"),
            bytes: entry.size,
        }
    }

    /// The width of the picture drawn for `a.png`.
    fn drawn(app: &App, scratch: &Scratch) -> Option<u32> {
        width_of(app, &at(scratch))
    }

    fn untyped_width(app: &App, scratch: &Scratch) -> Option<u32> {
        width_of(app, &Location::local(scratch.0.join("plain")))
    }

    fn width_of(app: &App, location: &Location) -> Option<u32> {
        match app.thumb_cache.latest(location)?.handle() {
            iced::widget::image::Handle::Rgba { width, .. } => Some(width),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_file_that_keeps_changing_has_one_request_running_and_one_waiting() {
        let scratch = Scratch::new("keeps-changing");
        let mut app = app(&scratch);
        let first = scratch.picture("a.png", 4, 1000);
        let task = watched(&mut app, &first);
        finish(&mut app, task).await;

        let second = scratch.picture("a.png", 8, 1001);
        let held = watched(&mut app, &second);
        let mut latest = second;
        for n in 0..5 {
            latest = scratch.picture("a.png", 12 + n, 1002 + u64::from(n));
            let more = watched(&mut app, &latest);
            finish(&mut app, more).await;
            assert_eq!(app.thumb_inflight.len(), 1);
            assert_eq!(app.thumb_queue.len(), 1);
            assert_eq!(drawn(&app, &scratch), Some(4), "the old picture stays");
        }
        finish(&mut app, held).await;

        assert!(
            app.thumb_cache
                .get_for(&at(&scratch), stamp(&latest))
                .is_some()
        );
        assert_eq!(drawn(&app, &scratch), Some(16));
        assert!(app.thumb_inflight.is_empty() && app.thumb_queue.is_empty());
    }

    /// Editors often save by writing another file and renaming it over.
    #[tokio::test]
    async fn a_file_replaced_by_a_rename_gets_its_new_picture() {
        let scratch = Scratch::new("renamed-over");
        let mut app = app(&scratch);
        let old = scratch.picture("a.png", 4, 1000);
        let held = watched(&mut app, &old);

        scratch.picture("new.png", 8, 2000);
        std::fs::rename(scratch.0.join("new.png"), scratch.0.join("a.png")).expect("renamed");
        let new = scratch.dated("a.png", 2000);
        let while_held = watched(&mut app, &new);
        finish(&mut app, while_held).await;
        finish(&mut app, held).await;

        assert_eq!(drawn(&app, &scratch), Some(8));
    }

    #[tokio::test]
    async fn a_file_that_stops_being_a_picture_loses_it() {
        let scratch = Scratch::new("not-a-picture");
        let mut app = app(&scratch);
        let old = scratch.picture("a.png", 4, 1000);
        let task = watched(&mut app, &old);
        finish(&mut app, task).await;
        assert_eq!(drawn(&app, &scratch), Some(4));

        std::fs::write(scratch.0.join("a.png"), "plain text").expect("written");
        let text = scratch.dated("a.png", 2000);
        let task = watched(&mut app, &text);
        finish(&mut app, task).await;

        assert_eq!(drawn(&app, &scratch), None);
    }

    /// A write while the folder was being listed has no event left to
    /// report it: the discarded result makes the app read the row again.
    #[tokio::test(start_paused = true)]
    async fn a_listing_that_is_out_of_date_is_read_again() {
        let scratch = Scratch::new("stale-listing");
        let mut app = app(&scratch);
        let listed = scratch.picture("a.png", 4, 1000);
        scratch.picture("a.png", 8, 2000);
        let before = tokio::time::Instant::now();
        let task = watched(&mut app, &listed);
        finish(&mut app, task).await;

        assert_eq!(drawn(&app, &scratch), Some(8));
        assert_eq!(before.elapsed(), FIRST_HOLD);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_moved_away_and_put_back_with_its_old_date_gets_its_picture() {
        let scratch = Scratch::new("put-back");
        let mut app = app(&scratch);
        let entry = scratch.picture("a.png", 4, 1000);
        let held = watched(&mut app, &entry);
        let aside = scratch.0.join("aside");
        std::fs::rename(scratch.0.join("a.png"), &aside).expect("moved");
        send(&mut app, dirview::Message::Watch(vec![removed("a.png")])).unrun();
        // The request finds nothing where the file was.
        let ready = results(held).await;
        std::fs::rename(&aside, scratch.0.join("a.png")).expect("put back");
        let back = watched(&mut app, &entry);
        for message in ready {
            let task = app.update(message);
            finish(&mut app, task).await;
        }
        finish(&mut app, back).await;

        assert_eq!(drawn(&app, &scratch), Some(4));
    }

    /// A result for `location` as if a generation had just ended.
    fn end(app: &mut App, location: &Location, made: Thumbnail) -> Task<Message> {
        let stamp = app.thumb_inflight[location];
        app.update(Message::ThumbnailReady(location.clone(), stamp, made))
    }

    /// Five pictures, listed in order: the last one has to wait for a slot.
    fn five(scratch: &Scratch, app: &mut App) -> Vec<Location> {
        let names = ["a.png", "b.png", "c.png", "d.png", "e.png"];
        let entries = names.map(|name| scratch.picture(name, 4, 1000));
        let dir = app.focused_view().expect("a view").location().clone();
        send(app, dirview::Message::Listed(dir, Ok(entries.to_vec()))).unrun();
        names
            .map(|name| Location::local(scratch.0.join(name)))
            .to_vec()
    }

    #[tokio::test]
    async fn files_that_keep_changing_do_not_starve_one_that_waits() {
        let scratch = Scratch::new("starve");
        let mut app = app(&scratch);
        let files = five(&scratch, &mut app);
        let (changing, quiet) = files.split_at(THUMB_MAX_CONCURRENT);
        assert!(!app.thumb_inflight.contains_key(&quiet[0]));

        // All four change before any of them ends.
        for name in ["a.png", "b.png", "c.png", "d.png"] {
            let entry = scratch.picture(name, 8, 2000);
            watched(&mut app, &entry).unrun();
        }
        end(&mut app, &changing[0], Thumbnail::Failed).unrun();

        assert!(app.thumb_inflight.contains_key(&quiet[0]));
        // Then the file that asked again, as the next slot comes free.
        end(&mut app, &changing[1], Thumbnail::Failed).unrun();
        assert!(app.thumb_inflight.contains_key(&changing[0]));
    }

    #[tokio::test]
    async fn a_changing_file_waits_longer_each_time_and_a_quiet_one_not_at_all() {
        let scratch = Scratch::new("hold");
        let mut app = app(&scratch);
        let location = at(&scratch);
        let mut delays = Vec::new();
        let mut serials = Vec::new();
        for n in 0..5 {
            let entry = scratch.picture("a.png", 4 + n, 1000 + u64::from(n));
            watched(&mut app, &entry).unrun();
            assert!(app.thumb_inflight.contains_key(&location), "round {n}");
            end(&mut app, &location, Thumbnail::Changed).unrun();

            let hold = &app.thumb_held[&location];
            delays.push(hold.delay);
            let serial = hold.timer.expect("a timer");
            serials.push(serial);
            // A newer version waits out the delay.
            let newer = scratch.picture("a.png", 4 + n, 1500 + u64::from(n));
            watched(&mut app, &newer).unrun();
            assert!(app.thumb_inflight.is_empty(), "held, round {n}");
            // An earlier timer ends nothing.
            hold_over(&mut app, &location, serial - 1).await;
            assert!(app.thumb_inflight.is_empty());
            hold_over(&mut app, &location, serial).await;
            // That attempt succeeds as far as the delay is concerned only
            // if it is not discarded too.
            assert!(app.thumb_inflight.contains_key(&location));
            app.thumb_inflight.clear();
        }
        let ms = Duration::from_millis;
        assert_eq!(delays, [500, 1000, 2000, 4000, 4000].map(ms));

        // A result that is not discarded ends the matter.
        let entry = scratch.picture("a.png", 4, 3000);
        watched(&mut app, &entry).unrun();
        end(&mut app, &location, Thumbnail::Failed).unrun();
        assert!(app.thumb_held.is_empty());

        let quiet = scratch.picture("b.png", 4, 1000);
        let task = watched(&mut app, &quiet);
        finish(&mut app, task).await;
        assert!(app.thumb_held.is_empty());
    }

    /// Only a listing that never agrees with the disk gets here.
    #[tokio::test]
    async fn one_version_is_not_retried_for_ever() {
        let scratch = Scratch::new("for-ever");
        let mut app = app(&scratch);
        let location = at(&scratch);
        let entry = scratch.picture("a.png", 4, 1000);
        watched(&mut app, &entry).unrun();
        for round in 1..=3 {
            end(&mut app, &location, Thumbnail::Changed).unrun();
            let Some(serial) = app.thumb_held.get(&location).and_then(|hold| hold.timer) else {
                assert_eq!(round, 3);
                break;
            };
            hold_over(&mut app, &location, serial).await;
        }
        assert!(app.thumb_held.is_empty() && app.thumb_inflight.is_empty());
        assert!(app.thumb_failed.contains_key(&location));
    }

    /// Rows without a file that could have a picture are not asked about at
    /// all, so scrolling to them sends nothing.
    #[tokio::test]
    async fn a_file_scrolled_away_after_its_delay_starts_from_the_first_delay() {
        let scratch = Scratch::new("scrolled-away");
        let mut app = app(&scratch);
        let location = at(&scratch);
        let mut entries: Vec<FileEntry> = (0..200)
            .map(|n| FileEntry {
                name: format!("folder-{n:03}").into(),
                kind: EntryKind::Directory,
                size: 0,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect();
        entries.push(scratch.picture("a.png", 4, 1000));
        let dir = Location::local(&scratch.0);
        send(&mut app, dirview::Message::Listed(dir, Ok(entries))).unrun();
        // Tall enough for every row, so the picture is asked for.
        let tall = iced::Size::new(800.0, 100_000.0);
        send(&mut app, dirview::Message::ListingResized(tall)).unrun();
        end(&mut app, &location, Thumbnail::Changed).unrun();
        let serial = app.thumb_held[&location].timer.expect("a timer");
        let short = iced::Size::new(800.0, 100.0);

        // While the delay runs, scrolled away, it is kept.
        send(&mut app, dirview::Message::ListingResized(short)).unrun();
        assert!(app.thumb_held.contains_key(&location));

        send(&mut app, dirview::Message::ListingResized(tall)).unrun();
        hold_over(&mut app, &location, serial).await;
        app.thumb_inflight.clear();
        send(&mut app, dirview::Message::ListingResized(short)).unrun();

        assert!(app.thumb_held.is_empty());
    }

    #[tokio::test]
    async fn leaving_the_folder_forgets_holds_and_turns() {
        let scratch = Scratch::new("leave");
        let mut app = app(&scratch);
        let entry = scratch.picture("a.png", 4, 1000);
        watched(&mut app, &entry).unrun();
        end(&mut app, &at(&scratch), Thumbnail::Changed).unrun();
        let serial = app.thumb_held[&at(&scratch)].timer.expect("a timer");

        let elsewhere = Location::local(scratch.0.join("elsewhere"));
        send(
            &mut app,
            dirview::Message::BreadcrumbClicked(elsewhere.clone()),
        )
        .unrun();

        assert!(app.thumb_held.is_empty() && app.thumb_turns.is_empty());
        hold_over(&mut app, &at(&scratch), serial).await;
        assert!(app.thumb_inflight.is_empty() && app.thumb_queue.is_empty());
    }

    /// A newer version waiting decides what is shown, so a failed older one
    /// must not take the picture away in between.
    #[tokio::test]
    async fn a_failure_with_a_newer_version_waiting_keeps_the_picture() {
        let scratch = Scratch::new("newer-waits");
        let mut app = app(&scratch);
        let first = scratch.picture("a.png", 4, 1000);
        let task = watched(&mut app, &first);
        finish(&mut app, task).await;

        let second = scratch.picture("a.png", 8, 2000);
        watched(&mut app, &second).unrun();
        let third = scratch.picture("a.png", 12, 3000);
        watched(&mut app, &third).unrun();
        end(&mut app, &at(&scratch), Thumbnail::Failed).unrun();

        assert_eq!(drawn(&app, &scratch), Some(4));
    }

    #[tokio::test]
    async fn a_failure_with_a_newer_version_at_its_sniff_keeps_the_picture() {
        let scratch = Scratch::new("newer-sniffed");
        let mut app = app(&scratch);
        let first = scratch.untyped(4, 1000);
        let task = watched(&mut app, &first);
        finish(&mut app, task).await;

        let second = scratch.untyped(8, 2000);
        let sniff = watched(&mut app, &second);
        for message in results(sniff).await {
            app.update(message).unrun();
        }
        let third = scratch.untyped(12, 3000);
        watched(&mut app, &third).unrun();
        let location = Location::local(scratch.0.join("plain"));
        end(&mut app, &location, Thumbnail::Failed).unrun();

        assert_eq!(untyped_width(&app, &scratch), Some(4));
    }

    #[tokio::test]
    async fn a_picture_that_grows_past_the_size_limit_loses_its_thumbnail() {
        let scratch = Scratch::new("too-big");
        let mut app = app(&scratch);
        let small = scratch.picture("a.png", 4, 1000);
        let task = watched(&mut app, &small);
        finish(&mut app, task).await;

        app.thumbnail_max_mb = 1;
        let mut big = scratch.picture("a.png", 4, 2000);
        big.size = 2 * 1024 * 1024;
        let task = watched(&mut app, &big);
        finish(&mut app, task).await;

        assert_eq!(drawn(&app, &scratch), None);
    }

    /// A file with no extension, so that only its content says what it is.
    #[tokio::test]
    async fn an_untyped_file_that_is_no_longer_a_picture_loses_its_thumbnail() {
        let scratch = Scratch::new("untyped-text");
        let mut app = app(&scratch);
        let picture = scratch.untyped(4, 1000);
        let task = watched(&mut app, &picture);
        finish(&mut app, task).await;
        assert_eq!(untyped_width(&app, &scratch), Some(4));

        std::fs::write(scratch.0.join("plain"), "just some words\n").expect("written");
        let text = scratch.dated("plain", 2000);
        let task = watched(&mut app, &text);
        finish(&mut app, task).await;

        assert_eq!(untyped_width(&app, &scratch), None);
    }

    #[tokio::test]
    async fn an_untyped_file_that_changes_during_its_sniff_is_sniffed_again() {
        let scratch = Scratch::new("untyped-sniff");
        let mut app = app(&scratch);
        let first = scratch.untyped(4, 1000);
        let task = watched(&mut app, &first);
        finish(&mut app, task).await;

        let second = scratch.untyped(8, 2000);
        let held = watched(&mut app, &second);
        let third = scratch.untyped(12, 3000);
        let task = watched(&mut app, &third);
        finish(&mut app, task).await;
        finish(&mut app, held).await;

        assert_eq!(untyped_width(&app, &scratch), Some(12));
        assert!(app.thumb_awaiting_sniff.is_empty());
    }

    /// The writes stop while the file is being held back.
    #[tokio::test(start_paused = true)]
    async fn the_last_write_of_a_busy_file_ends_up_drawn() {
        let scratch = Scratch::new("busy");
        let mut app = app(&scratch);
        let mut entry = scratch.picture("a.png", 4, 1000);
        let mut running = watched(&mut app, &entry);
        for n in 1..6 {
            // Rewritten while each attempt is under way.
            entry = scratch.picture("a.png", 4 + n, 1000 + u64::from(n));
            watched(&mut app, &entry).unrun();
            let mut next = Task::none();
            for message in results(running).await {
                let task = app.update(message);
                next = Task::batch([next, task]);
            }
            running = next;
        }
        finish(&mut app, running).await;

        assert_eq!(drawn(&app, &scratch), Some(9));
        assert!(app.thumb_held.is_empty());
    }

    /// A small generator, so that a failing order can be run again.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % limit
        }
    }

    const NAMES: [&str; 7] = [
        "a.png", "b.png", "c.png", "d.png", "e.png", "f.png", "plain",
    ];

    /// Whether a message carries rows of the folder.
    fn rows(message: &Message) -> bool {
        !matches!(
            message,
            Message::ThumbnailReady(..) | Message::SniffReady(..)
        )
    }

    /// A folder whose files change while their thumbnails are made, with
    /// everything the app is told arriving late.
    struct World {
        scratch: Scratch,
        app: App,
        /// The width of each file's picture, if it is one.
        pictures: [Option<u32>; NAMES.len()],
        /// Changes the watcher has not reported yet.
        unreported: Vec<usize>,
        /// Work the app asked for that has not run.
        tasks: Vec<Task<Message>>,
        /// What finished work said and the app has not heard.
        messages: Vec<Message>,
        clock: u32,
    }

    impl World {
        fn listing(&self) -> Vec<FileEntry> {
            NAMES
                .iter()
                .filter_map(|name| {
                    let metadata = std::fs::metadata(self.scratch.0.join(name)).ok()?;
                    Some(FileEntry {
                        name: (*name).into(),
                        kind: EntryKind::File,
                        size: metadata.len(),
                        modified: metadata.modified().ok(),
                        is_symlink: false,
                        mode: None,
                    })
                })
                .collect()
        }

        fn write(&mut self, file: usize, picture: bool) {
            self.clock += 1;
            let path = self.scratch.0.join(NAMES[file]);
            self.pictures[file] = picture.then_some(1 + self.clock % 100);
            match self.pictures[file] {
                Some(side) => image::RgbaImage::new(side, side)
                    .save_with_format(&path, image::ImageFormat::Png)
                    .expect("a picture"),
                None => std::fs::write(&path, "just some words\n").expect("written"),
            }
            self.scratch.dated(NAMES[file], u64::from(self.clock));
            self.unreported.push(file);
        }

        /// Moves a file out of the folder, or back with its old date.
        fn move_away_or_back(&mut self, file: usize) {
            let here = self.scratch.0.join(NAMES[file]);
            let aside = self.scratch.0.join(format!("aside-{file}"));
            if std::fs::rename(&here, &aside).is_err() && std::fs::rename(&aside, &here).is_err() {
                return;
            }
            self.unreported.push(file);
        }

        fn report(&mut self, which: usize) {
            let file = self.unreported.remove(which);
            let name = NAMES[file].into();
            let event = if self.scratch.0.join(NAMES[file]).exists() {
                DirEvent::Changed(name)
            } else {
                DirEvent::Removed(name)
            };
            let task = send(&mut self.app, dirview::Message::Watch(vec![event]));
            self.tasks.push(task);
        }

        async fn run(&mut self, which: usize) {
            let task = self.tasks.remove(which);
            self.messages.extend(results(task).await);
        }

        /// Rows arrive in the order they were read; results in any order.
        fn hear(&mut self, which: usize) {
            let which = if rows(&self.messages[which]) {
                self.messages.iter().position(rows).unwrap_or(which)
            } else {
                which
            };
            let message = self.messages.remove(which);
            let task = self.app.update(message);
            self.tasks.push(task);
        }

        fn leave_and_return(&mut self) {
            // Rows already read reach the view before a later listing does.
            while let Some(which) = self.messages.iter().position(rows) {
                self.hear(which);
            }
            let dir = self.app.focused_view().expect("a view").location().clone();
            let elsewhere = dir.join(std::ffi::OsStr::new("elsewhere"));
            send(
                &mut self.app,
                dirview::Message::BreadcrumbClicked(elsewhere),
            )
            .unrun();
            send(
                &mut self.app,
                dirview::Message::BreadcrumbClicked(dir.clone()),
            )
            .unrun();
            // The new listing is as the disk is now.
            self.unreported.clear();
            let listed = dirview::Message::Listed(dir, Ok(self.listing()));
            let task = send(&mut self.app, listed);
            self.tasks.push(task);
        }

        async fn step(&mut self, random: &mut Random) {
            let file = random.below(NAMES.len());
            match random.below(16) {
                0..=2 => self.write(file, true),
                3 => self.write(file, false),
                // Not the untyped file: moved away during its sniff, it is
                // recorded as unreadable for that date (a known limit).
                4 if NAMES[file] != "plain" => self.move_away_or_back(file),
                5..=6 if !self.unreported.is_empty() => {
                    self.report(random.below(self.unreported.len()));
                }
                7..=9 if !self.tasks.is_empty() => {
                    self.run(random.below(self.tasks.len())).await;
                }
                10..=13 if !self.messages.is_empty() => {
                    self.hear(random.below(self.messages.len()));
                }
                14 => {
                    let size = iced::Size::new(800.0, 2000.0);
                    let task = send(&mut self.app, dirview::Message::ListingResized(size));
                    self.tasks.push(task);
                }
                15 if random.below(4) == 0 => self.leave_and_return(),
                _ => {}
            }
        }

        /// The changes stop; nothing but what is already under way happens.
        async fn settle(&mut self) {
            for _ in 0..10_000 {
                if !self.unreported.is_empty() {
                    self.report(0);
                } else if !self.tasks.is_empty() {
                    self.run(0).await;
                } else if !self.messages.is_empty() {
                    self.hear(0);
                } else {
                    return;
                }
            }
            panic!("still busy");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn any_order_of_changes_and_results_ends_with_the_final_pictures() {
        for seed in 0..60 {
            let scratch = Scratch::new(&format!("order-{seed}"));
            let app = app(&scratch);
            let mut world = World {
                scratch,
                app,
                pictures: [None; NAMES.len()],
                unreported: Vec::new(),
                tasks: Vec::new(),
                messages: Vec::new(),
                clock: 0,
            };
            let mut random = Random(seed);
            for _ in 0..150 {
                world.step(&mut random).await;
            }
            world.settle().await;

            for (file, name) in NAMES.iter().enumerate() {
                let location = Location::local(world.scratch.0.join(name));
                if world.scratch.0.join(name).exists() {
                    let drawn = width_of(&world.app, &location);
                    assert_eq!(drawn, world.pictures[file], "seed {seed}, {name}");
                }
            }
            assert!(world.app.thumb_inflight.is_empty(), "seed {seed}");
            assert!(world.app.thumb_queue.is_empty(), "seed {seed}");
            assert!(world.app.thumb_awaiting_sniff.is_empty(), "seed {seed}");
        }
    }
}
