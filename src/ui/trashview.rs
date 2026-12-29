//! The Trash browser (Stage 9): a synthetic, read-mostly directory-view-
//! shaped surface reachable from the sidebar's Trash place — list what's
//! in the trash, restore an item, or empty everything. Not a
//! literal `DirectoryView` (it doesn't navigate, has no `Backend`, no
//! selection/keyboard-cursor model) — the stage's "synthetic
//! `DirectoryView`" wording means "the same *idea*: self-contained state
//! plus a `Message`/`Task`-driven `update`, composed beside the sidebar
//! the way `ui::explorer` composes a real `DirectoryView`", not the same
//! struct. `main.rs::App` swaps this in for the ordinary explorer body
//! whenever the active location is the sidebar's trash sentinel
//! (`core::places::trash_location()`) — see that function's doc comment
//! for the swap mechanics.
//!
//! Deliberately minimal for a first cut, documented as such rather than
//! silently thin:
//! - **No selection/keyboard model.** Each row's own "Restore" button acts
//!   on that row alone; there is no multi-select restore or keyboard
//!   navigation yet (`main.rs` also stops feeding the keyboard
//!   subscription into the hidden background `DirectoryView` while this is
//!   showing — see its own doc comment — so there's nothing *accidentally*
//!   reachable by keyboard here either). Trash browsing is a "get one
//!   thing back" surface, not a primary workflow, so this is a reasonable
//!   v1 scope cut, not an oversight.
//! - **No per-item permanent-delete-from-trash.** Only "Empty Trash"
//!   (everything at once, gated on `files.toml`'s `confirm-empty-trash`)
//!   and "Restore" (one item) exist.
//! - Every list/restore/empty call runs through `core::fs::trash` inside
//!   `tokio::task::spawn_blocking` (the same posture `modules::local`'s
//!   own `run_blocking` takes for its `std::fs` calls) — this view never
//!   touches `std::fs` itself, keeping the "trash is local-only,
//!   core/fs/trash.rs is the one exception" boundary in one place.
//!
//! # Other disks
//!
//! An item deleted from another disk stays on that disk, so the list is the
//! home trash followed by the trash of each disk. The disks are the ones the
//! sidebar shows ([`TrashView::set_disks`]) and any that this window has
//! deleted something from ([`TrashView::note_trashed`]), which covers what
//! UDisks doesn't report, such as a network folder.
//!
//! Each disk is read by itself and shown as soon as it answers, so one that
//! is slow or gone holds up nothing. One that hasn't answered after
//! [`PATIENCE`] is named in a line above the list; its items still come in
//! if it answers later. A disk never has more than one read running.
//!
//! Empty Trash deletes the items that were listed when the button was
//! pressed ([`TrashView::asked`]), whatever has turned up since.
//!
//! # Keeping the list up to date
//!
//! The owner reads the list again when its own file work ends. Changes made by
//! other programs are reported by inotify ([`TrashView::subscription`]): each
//! `files` and `info` folder that exists is watched, and a change reads that
//! one trash again. A trash that appears while the view is open, made by
//! another program, has no folder to watch yet and shows at the next read.
//!
//! A disk that is unmounted or mounted is told by the mount table
//! (`core::mounts`), and read again. That covers a mount made by hand, and a
//! disk that the disk service never reported.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use iced::futures::stream::{self, BoxStream, StreamExt};
use iced::widget::{Space, button, column, container, row, scrollable, text};
use iced::{Center, Element, Fill, Length, Subscription, Task};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style};

use crate::core::failure::{Incident, Operation};
use crate::core::fs::entry::EntryKind;
use crate::core::fs::format::format_record_date;
use crate::core::fs::trash::{self, DiskTrash, TrashId, TrashedItem, Undeleted, WatchedFolder};
use crate::core::mounts::{self, Mounts};
use crate::core::udisks::Mount;
use crate::core::vfs::{Location, VfsError};
use crate::ui::dirview::debounced;
use crate::ui::display_name::{self, readable, readable_words};
use crate::ui::fitted_line::FittedLine;
use crate::ui::fitted_sentence::{Cut, FittedSentence};
use crate::ui::fresh_pointer::FreshPointer;
use crate::ui::question_strip::QuestionStrip;
use crate::ui::short_window::{Ends, Fit};
use crate::{tr, tr_static};

/// The two fixed cells at the tail of a trash row. Layout-specific to this
/// surface's row shape, not midgard design-system sizes — the same
/// distinction `ui::dirview::list`'s `SIZE_COLUMN`/`DATE_COLUMN` draw (and
/// `window.rs`'s `RESIZE_EDGE` before them).
///
/// They are *fixed* for the same reason the list's are: everything else in
/// the row is either a token-sized box (the glyph) or the one `Fill` cell
/// (the two label lines), so pinning these two is what makes the `Fill`
/// cell's width derivable from the row's own width. Left `Shrink`, both
/// would be font-measurement-dependent and no honest budget could be
/// computed for the labels beside them.
///
/// `DATE_COLUMN` carries `TrashedItem::deletion_date`, shown as the list
/// shows dates: 16 characters in the mono face at
/// `typography.roles.secondary.size`, in the same 168 px `list.rs` gives its own
/// date column.
const DATE_COLUMN: f32 = 168.0;
/// `RESTORE_COLUMN` carries the row's Restore button, whose natural width
/// is `2 × PADDINGS.strip[1]` (20) + `sizes.icon_row` (16) +
/// `sizes.gap_tight` (4) + the word "Restore" at `typography.roles.label.size`
/// (~42 px at the design language's 0.55 em average advance) ≈ 82 px. 104
/// leaves the label a comfortable margin without letting the button's
/// chrome grow into the name.
const RESTORE_COLUMN: f32 = 104.0;

/// How many *width units* of text fit on one of a trash row's two label
/// lines at a given view width — this surface's analogue of
/// `ui::dirview::list::name_unit_budget`, and derived the same way: from a
/// measured width rather than a token, because the labels cell is the row's
/// `Fill` cell.
///
/// Every subtraction is one thing the row actually spends its width on,
/// read straight off `item_row`'s layout:
///
/// - `2.0 * pill_gap` — the row's own `padding([pill_gap / 2, pill_gap])`,
///   one gap on each side.
/// - `icon_row` — the kind glyph at the head of the row.
/// - `3.0 * pill_gap` — the row's `.spacing(pill_gap)`, which falls in the
///   three seams between its four children (glyph, labels, date, Restore).
/// - `DATE_COLUMN` and `RESTORE_COLUMN` — the two fixed cells above, which
///   take their width before the `Fill` labels cell sees any.
///
/// Nothing is subtracted for the scrollbar, deliberately, for the reason
/// `list.rs::name_unit_budget` spells out in full: iced's default
/// `Scrollable` reserves no layout width for its bar (this file never sets
/// `.spacing()` on the scrollable, which is what would turn the overlay
/// into a reserved gutter), so subtracting a guessed bar width would be
/// paying for space that was never taken.
///
/// Called twice per row, with a different `font` each time, because the two
/// lines are set at different sizes: the name at `typography.roles.body.size`,
/// the original path at `typography.roles.secondary.size`. They share the same
/// `available` because they share the same cell.
///
/// A window squeezed narrower than the two fixed cells makes `available`
/// negative. That is fine and upstream-documented: `unit_budget` saturates
/// a negative through `as usize` to 0 and then clamps to its floor of 4, so
/// the worst case is a name eliding to three narrow characters plus the
/// `…` — never a panic.
///
/// Pure function of four `f32`s, which is what makes it testable below
/// without a `Theme` or a renderer.
fn label_unit_budget(view_width: f32, font: f32, pill_gap: f32, icon_row: f32) -> usize {
    let available =
        view_width - 2.0 * pill_gap - icon_row - 3.0 * pill_gap - DATE_COLUMN - RESTORE_COLUMN;
    midgard::overflow::unit_budget(available, font)
}

/// How a trash row is laid out, by the width of the list.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RowLayout {
    /// The date and Restore under the name and the old path, which are this
    /// wide.
    Stacked(f32),
    /// Restore at the end of the row, the date still under the path.
    RestoreAtEnd(f32),
    /// Name and path, date, Restore: one column each.
    Columns,
}

/// The name and path keep `sizes.window_sidebar` before anything goes beside
/// them, Restore first, then the date: so they never get narrower as the
/// window gets wider. Outside [`RowLayout::Columns`] they are shown whole, in
/// as many lines as that takes.
fn row_layout(list_width: f32, pill_gap: f32, icon_row: f32, name_min: f32) -> RowLayout {
    // The row without its labels: padding, glyph and the gap after it.
    let room = (list_width - 3.0 * pill_gap - icon_row).max(0.0);
    let restore = RESTORE_COLUMN + pill_gap;
    let date = DATE_COLUMN + pill_gap;
    let labels = room.min(name_min);
    if room >= name_min + restore + date {
        RowLayout::Columns
    } else if room >= name_min + restore {
        RowLayout::RestoreAtEnd(labels)
    } else {
        RowLayout::Stacked(labels)
    }
}

/// How a name or path that is shown whole wraps. Between words, except where
/// there are right-to-left letters: a word that mixes them with others, as a
/// path often does, is then drawn wider than its line and loses letters at the
/// edge of the list. Between letters it stays inside.
fn whole_wrapping(line: &str) -> text::Wrapping {
    let right_to_left = |c| {
        matches!(c, '\u{0590}'..='\u{08FF}' | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFC}' | '\u{10800}'..='\u{10FFF}'
            | '\u{1E800}'..='\u{1EFFF}')
    };
    if line.chars().any(right_to_left) {
        text::Wrapping::Glyph
    } else {
        text::Wrapping::WordOrGlyph
    }
}

/// How long a disk may take to answer before the view says that its trash is
/// not shown.
const PATIENCE: Duration = Duration::from_secs(3);

/// The longest disk name shown, in width units, so that a question with two
/// of them stays short.
const DISK_NAME_UNITS: usize = 24;

/// A disk's name as the question before emptying and the notes show it. A
/// long one is cut between whole characters, as a file's name is.
/// Whoever formats a disk chooses its label.
fn disk_name(name: &OsStr) -> String {
    display_name::elide_end(&readable(name), DISK_NAME_UNITS)
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The home trash's contents (`core::fs::trash::list_from`) — from the initial `load()` the
    /// owner kicks off when switching into Trash, and from every reload
    /// this view triggers itself after a restore/empty.
    Loaded(Result<Vec<TrashedItem>, VfsError>),
    /// The same for the disk with this top folder, and the number of the read
    /// that found it.
    DiskLoaded(PathBuf, u64, Result<DiskTrash, VfsError>),
    /// What a read of the home trash sends: its number, its folders to watch,
    /// and then what [`Self::Loaded`] carries.
    HomeRead(u64, Vec<WatchedFolder>, Result<Vec<TrashedItem>, VfsError>),
    /// Something changed in the trash of the disk with this top folder, or in
    /// the home trash (`None`).
    Changed(Option<PathBuf>),
    /// The mount table changed.
    MountsChanged,
    /// [`PATIENCE`] is over for the disks read since; the number is that of
    /// the read that started the wait.
    PatienceOver(u64),
    /// A row's "Restore" button. By the item, not by its row: the list may be
    /// read again between the drawing of the button and the click.
    RestoreRequested(TrashId),
    /// The `core::fs::trash::restore` call `RestoreRequested` kicks off.
    /// Either outcome reloads the list (see `update`'s doc comment on that
    /// arm) — there's no per-item error slot this stage, a failed restore
    /// is worded to stderr and the row simply stays put.
    ///
    /// Carries the [`Incident`] minted when the request was made and the
    /// item's name captured then (the list may have reloaded since), so a
    /// late failure reports under its own request.
    RestoreResult(Incident, OsString, Result<PathBuf, VfsError>),
    /// The toolbar's "Empty Trash" button.
    EmptyRequested,
    /// The inline confirm strip's "Empty Trash" button (only reachable
    /// when `files.toml`'s `confirm-empty-trash` is true).
    EmptyConfirmClicked,
    /// The inline confirm strip's "Cancel" button.
    EmptyCancelClicked,
    /// The empty's outcome, with the incident minted when it was requested:
    /// the items that couldn't be deleted, or why the trash couldn't be read.
    EmptyResult(Incident, Result<Vec<Undeleted>, VfsError>),
}

/// Another disk, and what is known about its trash.
struct Disk {
    topdir: PathBuf,
    name: String,
    /// It is in the sidebar's list, and not only noted by a delete.
    mounted: bool,
    items: Vec<TrashedItem>,
    /// Why its trash, or a part of it, is not shown.
    problems: Vec<String>,
    /// Another part of it is.
    partly: bool,
    /// The number of the read that is running, if one is.
    reading: Option<u64>,
    /// Asked for again while a read was running.
    again: bool,
    /// The running read has taken longer than [`PATIENCE`].
    silent: bool,
    /// The folders of its trash to watch.
    watch: Vec<WatchedFolder>,
}

impl Disk {
    fn new(topdir: PathBuf, name: String, mounted: bool) -> Self {
        Disk {
            topdir,
            name,
            mounted,
            items: Vec::new(),
            problems: Vec::new(),
            partly: false,
            reading: None,
            again: false,
            silent: false,
            watch: Vec::new(),
        }
    }

    /// The lines that say what of its trash is not shown, and why.
    fn notes(&self) -> Vec<String> {
        let name = self.name.as_str();
        if self.silent {
            return vec![tr!("trash-disk-silent", name = name)];
        }
        let note = |reason: &String| {
            let reason = reason.as_str();
            if self.partly {
                tr!("trash-disk-partly-unreadable", name = name, reason = reason)
            } else {
                tr!("trash-disk-unreadable", name = name, reason = reason)
            }
        };
        self.problems.iter().map(note).collect()
    }

    /// Whether its whole trash is in the list as far as anybody knows.
    fn is_all_shown(&self) -> bool {
        self.reading.is_none() && !self.silent && self.problems.is_empty()
    }
}

pub struct TrashView {
    /// The home trash's folder; `None` when there is no home.
    home: Option<PathBuf>,
    /// What the home trash held when it was last read.
    home_items: Vec<TrashedItem>,
    /// The folders of the home trash to watch.
    home_watch: Vec<WatchedFolder>,
    /// Counts the reads of the home trash. Only the last one's answer counts,
    /// so that an older one never comes in last.
    home_reads: u64,
    /// It changed while it was being read, so it is read once more
    /// afterwards: a trash that keeps changing has one read running, not one
    /// for every change.
    home_again: bool,
    disks: Vec<Disk>,
    /// Where the mount table is read from.
    mount_table: PathBuf,
    /// The mount table as last read.
    mounts: Mounts,
    /// Counts the reads of disks.
    reads: u64,
    /// Everything shown: `home_items`, then each disk's.
    items: Vec<TrashedItem>,
    /// What Empty Trash was asked for: the items listed at that moment. The
    /// question is about these, and only these are deleted.
    asked: Vec<TrashedItem>,
    loading: bool,
    error: Option<String>,
    /// `files.toml`'s `confirm-empty-trash` knob, baked in at construction
    /// — the same "config knobs become fixed per-view state, not re-read
    /// live" posture `DirectoryView::new` takes for `sort`/`view_mode`/etc.
    confirm_empty_trash: bool,
    /// `true` while the inline "really empty the trash?" strip is showing
    /// in place of the ordinary toolbar — only reachable when
    /// `confirm_empty_trash` is set; otherwise `EmptyRequested` empties
    /// immediately and this never becomes `true`.
    confirming_empty: bool,
    /// An empty is running. A second one (a double click on the button)
    /// would trip over the items the first is deleting and report them.
    emptying: bool,
}

impl TrashView {
    pub fn new(confirm_empty_trash: bool) -> Self {
        TrashView {
            home: trash::home_trash_dir(),
            home_items: Vec::new(),
            home_watch: Vec::new(),
            home_reads: 0,
            home_again: false,
            disks: Vec::new(),
            mount_table: PathBuf::from(mounts::TABLE),
            mounts: Mounts::default(),
            reads: 0,
            items: Vec::new(),
            asked: Vec::new(),
            loading: false,
            error: None,
            confirm_empty_trash,
            confirming_empty: false,
            emptying: false,
        }
    }

    /// The same view on another home trash, for tests.
    pub fn with_home_trash(mut self, dir: PathBuf) -> Self {
        self.home = Some(dir);
        self
    }

    /// The same view on another mount table, for tests.
    #[cfg(test)]
    fn with_mount_table(mut self, table: PathBuf) -> Self {
        self.mounts = Mounts::read(&table);
        self.mount_table = table;
        self
    }

    /// The disks that are mounted now. One that is gone takes its items out
    /// of the list. `showing` says whether the view is on screen: only then
    /// are new disks read, because [`Self::load`] reads all of them anyway.
    pub fn set_disks(&mut self, mounts: &[Mount], showing: bool) -> Task<Message> {
        let mut old = std::mem::take(&mut self.disks);
        let mut unread = Vec::new();
        for mount in mounts {
            let known = old
                .iter()
                .position(|disk| disk.topdir == mount.mount_point)
                .map(|at| old.remove(at));
            let mut disk =
                known.unwrap_or_else(|| Disk::new(mount.mount_point.clone(), String::new(), false));
            if !disk.mounted {
                unread.push(disk.topdir.clone());
            }
            disk.mounted = true;
            disk.name = disk_name(OsStr::new(&mount.label));
            self.disks.push(disk);
        }
        // Never reported by UDisks: only reading it tells whether it is
        // still there.
        for disk in old.into_iter().filter(|disk| !disk.mounted) {
            unread.push(disk.topdir.clone());
            self.disks.push(disk);
        }
        self.merge();
        if !showing {
            return Task::none();
        }
        self.read_disks(|disk| unread.contains(&disk.topdir))
    }

    /// Something was moved to the trash: remembers its disk, so that the
    /// trash there is listed even when nothing reports the disk.
    pub fn note_trashed(&mut self, id: &TrashId) {
        let Some(topdir) = id.topdir() else {
            return;
        };
        if self.disks.iter().all(|disk| disk.topdir != topdir) {
            let name = topdir.file_name().unwrap_or(topdir.as_os_str());
            let name = disk_name(name);
            self.disks
                .push(Disk::new(topdir.to_path_buf(), name, false));
        }
    }

    /// How many items the trash holds (the status bar's count).
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// Whether a listing of the trash is in flight.
    pub fn is_loading(&self) -> bool {
        self.loading
            || self
                .disks
                .iter()
                .any(|disk| disk.reading.is_some() && !disk.silent)
    }

    /// Whether the last listing of the home trash failed and there is nothing
    /// from another disk to show instead.
    pub fn has_error(&self) -> bool {
        self.error.is_some() && self.items.is_empty()
    }

    /// The listed item `id` stands for; `None` when the list doesn't have it
    /// any more.
    fn listed(&self, id: &TrashId) -> Option<&TrashedItem> {
        self.items.iter().find(|item| item.id == *id)
    }

    /// What `message` would do to files, and to which item (no name for the
    /// whole trash); `None` when it changes nothing. The owner asks before
    /// passing the message on, so it can refuse while other file work runs.
    pub fn file_work(&self, message: &Message) -> Option<(Operation, OsString)> {
        match message {
            Message::RestoreRequested(id) => {
                let name = original_name(self.listed(id)?);
                Some((Operation::Restore, name))
            }
            // A second press while the trash is being emptied is ignored by
            // `start_empty`; it needs no notice.
            Message::EmptyRequested | Message::EmptyConfirmClicked if !self.emptying => {
                Some((Operation::EmptyTrash, OsString::new()))
            }
            _ => None,
        }
    }

    /// Fetches the trash's current contents — the owner calls this once
    /// when switching into Trash view; `update` calls it again itself
    /// after every restore/empty so the list is always what's actually on
    /// disk, never optimistically edited in place.
    ///
    /// Every disk is read by itself (see the module docs).
    pub fn load(&mut self) -> Task<Message> {
        self.error = None;
        // From before the disks are read, so that no change after that is
        // missed.
        self.mounts = Mounts::read(&self.mount_table);
        let home = self.read_home();
        let disks = self.read_disks(|_| true);
        Task::batch([home, disks])
    }

    /// Reads the home trash. A read that is running already is not waited
    /// for, and its answer is dropped.
    fn read_home(&mut self) -> Task<Message> {
        self.loading = true;
        self.home_again = false;
        self.home_reads += 1;
        let number = self.home_reads;
        let home = self.home.clone();
        let list_home = move || {
            let Some(home) = home else {
                return Ok((Vec::new(), Ok(Vec::new())));
            };
            let folders = trash::folders_to_watch(&home);
            Ok((folders, trash::list_from(&home)))
        };
        Task::perform(run_blocking(list_home), move |read| match read {
            Ok((folders, result)) => Message::HomeRead(number, folders, result),
            Err(err) => Message::HomeRead(number, Vec::new(), Err(err)),
        })
    }

    /// Reports changes other programs make to the trash. The owner runs this
    /// only while the view is on screen.
    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch(
            self.watched()
                .into_iter()
                .map(|watched| Subscription::run_with(watched, watch)),
        )
    }

    /// Reports disks that are mounted and unmounted. The owner runs this only
    /// while the view is on screen, as [`Self::subscription`].
    pub fn mounts_subscription(&self) -> Subscription<Message> {
        Subscription::run_with(self.mount_table.clone(), watch_mounts)
    }

    /// Every folder to watch, with the top folder of its disk.
    fn watched(&self) -> Vec<Watched> {
        let home = self.home_watch.iter().map(|folder| (None, folder.clone()));
        let disks = self.disks.iter().flat_map(|disk| {
            let topdir = Some(disk.topdir.clone());
            let folders = disk.watch.iter().cloned();
            folders.map(move |folder| (topdir.clone(), folder))
        });
        home.chain(disks).collect()
    }

    /// Reads the trash of each disk that `wanted` picks. One that is being
    /// read already is read again afterwards.
    fn read_disks(&mut self, wanted: impl Fn(&Disk) -> bool) -> Task<Message> {
        self.reads += 1;
        let read = self.reads;
        let mut tasks = Vec::new();
        for disk in self.disks.iter_mut().filter(|disk| wanted(disk)) {
            if disk.reading.is_some() {
                disk.again = true;
                continue;
            }
            disk.reading = Some(read);
            let topdir = disk.topdir.clone();
            tasks.push(Task::perform(
                list_disk_on_a_thread(topdir.clone()),
                move |result| Message::DiskLoaded(topdir.clone(), read, result),
            ));
        }
        if !tasks.is_empty() {
            // One timer for this read, not a tick.
            tasks.push(Task::perform(
                async { tokio::time::sleep(PATIENCE).await },
                move |()| Message::PatienceOver(read),
            ));
        }
        Task::batch(tasks)
    }

    /// Puts [`Self::items`] together again. An item that two disks list is
    /// shown once: a disk can be mounted at two points, or part of it can be.
    fn merge(&mut self) {
        // The home trash is one listing, so nothing is in it twice.
        let mut seen: HashSet<_> = self.home_items.iter().filter_map(|i| i.id.slot()).collect();
        let on_disks = self.disks.iter().flat_map(|disk| &disk.items);
        let new = on_disks.filter(|item| item.id.slot().is_none_or(|slot| seen.insert(slot)));
        self.items = self.home_items.iter().chain(new).cloned().collect();
    }

    /// Whether what was asked for is everything there is: all of the trash is
    /// in the list, and the list hasn't changed since.
    fn asked_for_everything(&self) -> bool {
        !self.loading
            && self.error.is_none()
            && self.disks.iter().all(Disk::is_all_shown)
            && self
                .asked
                .iter()
                .map(|item| &item.id)
                .eq(self.items.iter().map(|item| &item.id))
    }

    /// The question before emptying: what [`Self::asked`] holds, in words.
    /// `cut` shortens a disk's name where the question has no room for it.
    fn empty_question(&self, cut: &Cut<'_>) -> String {
        let on = |topdir: &Path| {
            self.asked
                .iter()
                .any(|item| item.id.topdir() == Some(topdir))
        };
        let names: Vec<&str> = self
            .disks
            .iter()
            .filter(|disk| on(&disk.topdir))
            .map(|disk| disk.name.as_str())
            .collect();
        let disks = match names.as_slice() {
            [] if self.asked_for_everything() => return tr!("trash-confirm-empty"),
            // Something else is there or may be, or a disk was unplugged while
            // the question is open. Only what was listed is deleted.
            [] => return tr!("trash-confirm-empty-listed", count = self.asked.len()),
            [name] => tr!("trash-disks-one", name = cut(name)),
            [name, other] => tr!("trash-disks-two", name = cut(name), other = cut(other)),
            [name, others @ ..] => tr!("trash-disks-many", name = cut(name), count = others.len()),
        };
        tr!(
            "trash-confirm-empty-disks",
            count = self.asked.len(),
            disks = disks
        )
    }

    /// Reads the trash of each disk whose mount is not what it was: it has
    /// gone, or it is there again.
    fn mounts_changed(&mut self) -> Task<Message> {
        let now = Mounts::read(&self.mount_table);
        let before = std::mem::replace(&mut self.mounts, now);
        let mut changed = Vec::new();
        for disk in &mut self.disks {
            if before.holding(&disk.topdir) != self.mounts.holding(&disk.topdir) {
                // Its watches ended with the old mount, even if the folders
                // look the same now: without this they are not set up again.
                disk.watch.clear();
                changed.push(disk.topdir.clone());
            }
        }
        self.read_disks(|disk| changed.contains(&disk.topdir))
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Loaded(result) => {
                self.loading = false;
                match result {
                    Ok(items) => {
                        self.home_items = items;
                        self.error = None;
                    }
                    Err(err) => {
                        self.home_items.clear();
                        // A server words it: cleaned like a name before it is shown.
                        self.error = Some(readable_words(&err.to_string()));
                    }
                }
                self.merge();
                if std::mem::take(&mut self.home_again) {
                    return self.read_home();
                }
                Task::none()
            }
            Message::HomeRead(number, folders, result) => {
                if number != self.home_reads {
                    return Task::none();
                }
                self.home_watch = folders;
                self.update(Message::Loaded(result))
            }
            Message::Changed(None) if self.loading => {
                self.home_again = true;
                Task::none()
            }
            Message::Changed(None) => self.read_home(),
            Message::Changed(Some(topdir)) => self.read_disks(|disk| disk.topdir == topdir),
            Message::DiskLoaded(topdir, read, result) => {
                // An answer for a disk that was unplugged since, even if it
                // is back by now, is not wanted.
                let Some(disk) = self
                    .disks
                    .iter_mut()
                    .find(|disk| disk.topdir == topdir && disk.reading == Some(read))
                else {
                    return Task::none();
                };
                disk.reading = None;
                disk.silent = false;
                let again = std::mem::take(&mut disk.again);
                let found = result.unwrap_or_else(|err| DiskTrash {
                    problems: vec![err],
                    ..DiskTrash::default()
                });
                disk.items = found.items;
                disk.partly = found.partly;
                disk.problems = found
                    .problems
                    .iter()
                    .map(|problem| readable_words(&problem.to_string()))
                    .collect();
                disk.watch = found.watch;
                self.merge();
                // Something changed while it was being read. What was found is
                // shown all the same, or a disk that keeps changing would
                // never be shown.
                if again {
                    return self.read_disks(|disk| disk.topdir == topdir);
                }
                Task::none()
            }
            Message::MountsChanged => self.mounts_changed(),
            Message::PatienceOver(read) => {
                for disk in &mut self.disks {
                    if disk.reading.is_some_and(|started| started <= read) {
                        // What it held before may be gone; it can't be asked.
                        disk.silent = true;
                        disk.items.clear();
                    }
                }
                self.merge();
                Task::none()
            }
            Message::RestoreRequested(id) => {
                let Some(item) = self.listed(&id) else {
                    return Task::none();
                };
                // Minted now, per request: two restores are two incidents.
                let incident = Incident::mint();
                let name = original_name(item);
                Task::perform(
                    run_blocking(move || trash::restore_or_explain(&id)),
                    move |result| Message::RestoreResult(incident, name.clone(), result),
                )
            }
            Message::RestoreResult(_incident, _name, result) => {
                if let Err(err) = &result {
                    eprintln!("skidbladnir: couldn't restore from trash: {err}");
                }
                // Reload either way: success removes the restored row,
                // failure just re-confirms it's still there — there's no
                // per-item error slot this stage (see the module doc
                // comment's stated gaps).
                self.load()
            }
            Message::EmptyRequested => {
                if self.emptying {
                    return Task::none();
                }
                self.asked = self.items.clone();
                if self.confirm_empty_trash {
                    self.confirming_empty = true;
                    Task::none()
                } else {
                    self.start_empty()
                }
            }
            Message::EmptyConfirmClicked => {
                self.confirming_empty = false;
                self.start_empty()
            }
            Message::EmptyCancelClicked => {
                self.confirming_empty = false;
                self.asked.clear();
                Task::none()
            }
            Message::EmptyResult(_incident, result) => {
                self.emptying = false;
                if let Err(err) = &result {
                    eprintln!("skidbladnir: couldn't empty the trash: {err}");
                }
                self.load()
            }
        }
    }

    fn start_empty(&mut self) -> Task<Message> {
        if self.emptying {
            return Task::none();
        }
        self.emptying = true;
        let incident = Incident::mint();
        let home = self.home.clone();
        let asked = std::mem::take(&mut self.asked);
        Task::perform(
            run_blocking(move || Ok(trash::empty(home.as_deref(), asked))),
            move |result| Message::EmptyResult(incident, result),
        )
    }

    /// One line for each trash that can't be shown. The home trash's is the
    /// whole body when there is nothing else to list.
    fn notes(&self) -> Vec<String> {
        let home = self
            .error
            .as_deref()
            .filter(|_| !self.items.is_empty())
            .map(|reason| tr!("trash-home-unreadable", reason = reason));
        home.into_iter()
            .chain(self.disks.iter().flat_map(Disk::notes))
            .collect()
    }

    pub fn view<'a>(&'a self, t: &'a Theme) -> Element<'a, Message> {
        let toolbar_row = if self.confirming_empty {
            confirm_strip(t, |cut| self.empty_question(cut))
        } else {
            toolbar(t, !self.items.is_empty() && !self.emptying)
        };
        // Whose trash is missing from the list, and why. In one column with
        // the toolbar, so the list below stays the same child either way.
        let mut top = column![toolbar_row].spacing(t.sizes.pill_gap).width(Fill);
        for note in self.notes() {
            top = top.push(note_line(t, note));
        }

        let body: Element<'a, Message> = if self.items.is_empty()
            && let Some(err) = &self.error
        {
            midgard::widget::empty_state(t, Chrome::Window, err)
        } else if self.items.is_empty() {
            let message = if self.is_loading() {
                tr_static!("status-loading")
            } else {
                tr_static!("trash-empty-state")
            };
            midgard::widget::empty_state(t, Chrome::Window, message)
        } else {
            // `responsive` is how a widget learns its own width in iced
            // 0.14: the closure runs *inside* `Widget::layout`, after
            // limits are known, and is handed the `Size` this container
            // actually got — the only place in a `view()` where a real
            // pixel width exists, which is why the label budgets below can
            // be measurements instead of guesses. Same mechanism, same
            // posture as `ui::dirview::list::view`; see its comment for the
            // two rules the closure has to honour (it is `Fn`, re-run on
            // every relayout, and everything it captures — `&TrashView`,
            // `&Theme` — is cheap to copy; and it
            // returns the same tree shape every run, so the scrollable's
            // widget state, including its offset, survives a resize).
            //
            // It wraps only this branch, after the error/empty early
            // returns, exactly as the list view does: those branches build
            // a differently-shaped tree, and they change with *state*, not
            // with width.
            iced::widget::responsive(move |size| {
                let layout = row_layout(
                    size.width,
                    t.sizes.pill_gap,
                    t.sizes.icon_row,
                    t.sizes.window_sidebar,
                );
                let name_units = label_unit_budget(
                    size.width,
                    t.typography.roles.body.size,
                    t.sizes.pill_gap,
                    t.sizes.icon_row,
                );
                let path_units = label_unit_budget(
                    size.width,
                    t.typography.roles.secondary.size,
                    t.sizes.pill_gap,
                    t.sizes.icon_row,
                );
                let rows: Vec<Element<'a, Message>> = self
                    .items
                    .iter()
                    .map(|item| item_row(t, item, layout, name_units, path_units))
                    .collect();
                scrollable(column(rows).width(Fill))
                    .style(style::scrollable::rest(t, Chrome::Window))
                    .width(Fill)
                    .height(Fill)
                    .into()
            })
            .into()
        };

        // While "Empty the trash?" is asked, the list it is about can be
        // scrolled and nothing else.
        let body = crate::ui::shield::clear(body, self.confirming_empty);

        // `sizes.island_gap` between the toolbar island and the listing
        // below it — the identical seam `ui::explorer::view` puts between
        // `ui::header`'s toolbar and the directory view, so switching to
        // the trash browser doesn't change the window's rhythm.
        column![top, body]
            .spacing(t.sizes.island_gap)
            .width(Fill)
            .height(Fill)
            .into()
    }
}

/// The name `item` had before it was trashed, for wording a failed restore
/// ("Couldn't restore “a.txt” ..."), or else its name inside the trash.
fn original_name(item: &TrashedItem) -> OsString {
    let name = item.original_path.file_name();
    name.or_else(|| item.id.files_path().file_name())
        .unwrap_or_default()
        .to_owned()
}

/// Runs `f` on the blocking pool, turning a `JoinError` (the task
/// panicked) into a worded `VfsError` rather than propagating a panic —
/// the no-panic rule extends to background work, the same posture
/// `modules::local::run_blocking` already takes for its own `std::fs`
/// calls (not reused directly: that one is private to `modules::local` and
/// keyed to a `Location` for its error wording, this one to a bare
/// message, since `core::fs::trash`'s own functions already word their
/// errors against a `Path`).
async fn run_blocking<T, F>(f: F) -> Result<T, VfsError>
where
    F: FnOnce() -> Result<T, VfsError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(VfsError::Other {
            message: tr!("error-trash-internal", detail = join_err.to_string()),
        }),
    }
}

/// Lists the trash of the disk at `topdir` on a thread of its own.
///
/// Not `spawn_blocking`: a disk that never answers would hold that thread for
/// ever, and the runtime waits for all of those before the app can quit.
/// Nothing waits for this one. The `oneshot` channel carries its single
/// answer back; awaiting it blocks nobody.
async fn list_disk_on_a_thread(topdir: PathBuf) -> Result<DiskTrash, VfsError> {
    let (answer, answered) = futures::channel::oneshot::channel();
    let failed = |detail: String| VfsError::Other {
        message: tr!("error-trash-internal", detail = detail),
    };
    std::thread::Builder::new()
        .spawn(move || {
            // An error means nobody is waiting any more.
            let _ = answer.send(trash::list_disk(&topdir));
        })
        .map_err(|err| failed(err.to_string()))?;
    answered
        .await
        .unwrap_or_else(|gone| Err(failed(gone.to_string())))
}

/// A folder to watch, with the top folder of its disk (`None`: the home trash).
type Watched = (Option<PathBuf>, WatchedFolder);

/// [`Message::Changed`] for every burst of changes in one folder of a trash.
///
/// One more is sent once the watch is in place, so that nothing that happened
/// between the last read and then is missed, and one when the watch ends
/// because the folder is gone: the read after it says what is there instead.
///
/// A plain function, as `Subscription::run_with` requires; `watched` is the
/// subscription's identity.
fn watch(watched: &Watched) -> BoxStream<'static, Message> {
    let (topdir, folder) = watched.clone();
    let location = Location::local(folder.path);
    // Setting up the watch touches the disk, which may not answer.
    let started = tokio::task::spawn_blocking(move || {
        crate::modules::resolve(&location).and_then(|backend| backend.watch(&location))
    });
    stream::once(started)
        .flat_map(|events| match events {
            Ok(Some(events)) => stream::once(async {})
                .chain(debounced(events).map(|_| ()))
                .chain(stream::once(async {}))
                .boxed(),
            // Reading it again would end here again, for ever.
            Ok(None) | Err(_) => stream::empty().boxed(),
        })
        .map(move |()| Message::Changed(topdir.clone()))
        .boxed()
}

/// [`Message::MountsChanged`] for every change of the mount table at `table`
/// (a plain function, as [`watch`] is).
// `run_with` passes a reference to exactly the type it was given.
#[allow(clippy::ptr_arg)]
fn watch_mounts(table: &PathBuf) -> BoxStream<'static, Message> {
    mounts::watch(table.clone())
        .map(|()| Message::MountsChanged)
        .boxed()
}

/// One line of small text under the toolbar.
fn note_line<'a>(t: &'a Theme, note: String) -> Element<'a, Message> {
    container(
        text(note)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font(t))
            .color(t.ground(Chrome::Window).text.secondary.into_iced()),
    )
    .width(Fill)
    .padding([0.0, t.sizes.pill_gap])
    .into()
}

/// `can_empty`: there is something to delete, and it isn't being deleted
/// already. Without it the button is drawn disabled.
fn toolbar<'a>(t: &'a Theme, can_empty: bool) -> Element<'a, Message> {
    let title = text(tr!("trash-title"))
        .size(t.typography.roles.dialog_title.size)
        .font(convert::display_font(t))
        .color(t.ground(Chrome::Window).text.primary.into_iced());

    let empty_content = row![
        icon::icon(
            t,
            Icon::Trash2,
            t.sizes.icon_row,
            t.ground(Chrome::Window).control.rest_text.into_iced()
        ),
        text(tr!("trash-empty-button"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center);
    let mut empty_button = button(empty_content)
        .style(style::button::rest(t, Chrome::Window))
        .padding(PADDINGS.pill_button);
    if can_empty {
        empty_button = empty_button.on_press(Message::EmptyRequested);
    }

    // The trash browser's toolbar is the same chrome region `ui::header`'s
    // is, so it takes the same recessed `style::container::inset` ground
    // (Stage 12) rather than sitting on the listing's plain surface.
    // In a narrow window the button goes under the title, so that its words
    // stay on one line. The strip then grows; the empty `Space` holds it at
    // the header's height otherwise.
    let ends = Ends::new(title, empty_button, t.sizes.pill_gap, Fit::default()).or_stacked();
    container(
        row![
            Space::new().height(t.sizes.window_header),
            container(ends).padding([t.sizes.pill_gap, 0.0]),
        ]
        .align_y(Center),
    )
    .style(style::container::inset(t, Chrome::Window))
    .width(Fill)
    .padding([0.0, t.sizes.pill_gap])
    .into()
}

/// The inline "really empty the trash?" strip — replaces the ordinary
/// toolbar in place (not a modal: CLAUDE.md's severity-by-wording posture
/// doesn't call for a scrim/dialog for a single static yes/no, unlike the
/// per-item conflict dialog `core::fs::ops` drives, which carries real
/// per-conflict data). `App` never sees this state at all — it's entirely
/// local to `TrashView`, the same "self-contained per-surface state"
/// posture `DirectoryView`'s own inline-rename state takes.
fn confirm_strip<'a>(
    t: &'a Theme,
    question: impl Fn(&Cut<'_>) -> String + 'a,
) -> Element<'a, Message> {
    // Takes as many lines as it needs, and scrolls where the window is too
    // low for them all.
    let label = FittedSentence::new(question, t.typography.roles.body.size, convert::ui_font(t))
        .color(t.ground(Chrome::Window).text.primary.into_iced())
        .lines(u8::MAX);
    let label = scrollable(label)
        .direction(scrollable::Direction::Vertical(
            // Beside the words, not over the ends of their lines.
            scrollable::Scrollbar::new().spacing(0.0),
        ))
        .style(style::scrollable::rest(t, Chrome::Window))
        .width(Fill);

    let cancel = button(
        text(tr!("action-cancel"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::rest(t, Chrome::Window))
    .padding(PADDINGS.pill_button)
    .on_press(Message::EmptyCancelClicked);

    let confirm = button(
        text(tr!("trash-empty-button"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::rest(t, Chrome::Window))
    .padding(PADDINGS.pill_button)
    .on_press(Message::EmptyConfirmClicked);
    // A double-click on the toolbar's button must not land on this one, which
    // can't be undone.
    let confirm = FreshPointer::new(confirm).clear_of_surroundings();

    // Takes the toolbar's own `style::container::inset` ground (Stage 12):
    // it *replaces* the toolbar in place, so it has to occupy the same
    // region, on the same surface — otherwise confirming would look like the
    // chrome band vanished. It is as high as the toolbar, and higher when the
    // question needs it. Beside the buttons the question keeps at least the
    // sidebar's width, as a row's name and path do; narrower, it goes above
    // them.
    container(QuestionStrip::new(
        label,
        cancel,
        confirm,
        t.sizes.pill_gap,
        t.sizes.window_header,
        t.sizes.window_sidebar,
    ))
    .style(style::container::inset(t, Chrome::Window))
    .width(Fill)
    .into()
}

/// One trash row: glyph, the two label lines, the deletion stamp, Restore.
///
/// Laid out as `layout` says. In columns, `name_units`/`path_units` are the
/// two width budgets `view` measured for
/// this frame (see [`label_unit_budget`]) — the row is handed them rather
/// than deriving them itself, so every row in a frame elides against the
/// same measurement.
fn item_row<'a>(
    t: &'a Theme,
    item: &'a TrashedItem,
    layout: RowLayout,
    name_units: usize,
    path_units: usize,
) -> Element<'a, Message> {
    let glyph = if item.is_symlink {
        Icon::Link
    } else if item.kind == EntryKind::Directory {
        Icon::Folder
    } else {
        Icon::File
    };
    let icon = icon::icon(
        t,
        glyph,
        t.sizes.icon_row,
        t.ground(Chrome::Window).text.primary.into_iced(),
    );

    // A line break or a change of direction in a name would upset the row.
    let name = display_name::readable(
        item.original_path
            .file_name()
            .unwrap_or(item.original_path.as_os_str()),
    );
    let path = display_name::readable(item.original_path.as_os_str());
    let secondary = t.ground(Chrome::Window).text.secondary.into_iced();

    // In columns both lines are cut to their cell. `truncate` is the style
    // guide's answer to text that doesn't fit (§7: cut at a width limit,
    // exactly one `…`, no motion), spending its budget in UAX #11 width
    // units. That count is only an estimate, for wide letters and for the
    // mono face above all, so [`FittedLine`] also measures the line and cuts
    // it again where it would run into the date.
    //
    // In the narrower layouts both are whole, wrapped as far as it takes
    // (see [`whole_wrapping`]).
    //
    // Only the *rendering* is changed. `item.original_path` and `item.id`
    // are untouched, so Restore still keys off the real path.
    let (name_text, original): (Element<'a, Message>, Element<'a, Message>) =
        if layout == RowLayout::Columns {
            let name = FittedLine::new(
                midgard::overflow::truncate(&name, name_units),
                t.typography.roles.body.size,
                convert::ui_font(t),
            );
            let path = FittedLine::new(
                midgard::overflow::truncate(&path, path_units),
                t.typography.roles.secondary.size,
                convert::mono_font(t),
            );
            (name.into(), path.color(secondary).into())
        } else {
            let wrapping = whole_wrapping(&name);
            let name = text(name)
                .size(t.typography.roles.body.size)
                .font(convert::ui_font(t))
                .width(Fill)
                .wrapping(wrapping);
            let wrapping = whole_wrapping(&path);
            let path = text(path)
                .size(t.typography.roles.secondary.size)
                .font(convert::mono_font(t))
                .color(secondary)
                .width(Fill)
                .wrapping(wrapping);
            (name.into(), path.into())
        };

    let date = text(format_record_date(&item.deletion_date))
        .size(t.typography.roles.secondary.size)
        .font(convert::mono_font(t))
        .color(secondary);

    let restore_content = row![
        icon::icon(
            t,
            Icon::RotateCcw,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        text(tr!("trash-restore"))
            .size(t.typography.roles.label.size)
            .font(convert::ui_font(t)),
    ]
    .spacing(t.sizes.gap_tight)
    .align_y(Center);
    let restore = button(restore_content)
        .style(style::button::bare(t, Chrome::Window))
        .padding(PADDINGS.strip)
        .on_press_with(|| Message::RestoreRequested(item.id.clone()));

    let labels = column![name_text, original].spacing(2.0);
    // The date and Restore cells at the end are pinned to their declared
    // widths (see `DATE_COLUMN`/`RESTORE_COLUMN`): `label_unit_budget` and
    // `row_layout` count on exactly these two numbers.
    let content = match layout {
        RowLayout::Columns => row![
            icon,
            labels.width(Fill),
            container(date).width(Length::Fixed(DATE_COLUMN)),
            restore.width(Length::Fixed(RESTORE_COLUMN)),
        ]
        .align_y(Center),
        RowLayout::RestoreAtEnd(width) => row![
            icon,
            labels.push(date).width(width),
            Space::new().width(Fill),
            restore.width(Length::Fixed(RESTORE_COLUMN)),
        ]
        .align_y(Center),
        RowLayout::Stacked(width) => row![icon, labels.push(date).push(restore).width(width)],
    };
    // Rows of many lines need more room between them.
    let between = if layout == RowLayout::Columns {
        t.sizes.pill_gap / 2.0
    } else {
        t.sizes.pill_gap
    };
    let content = content
        .spacing(t.sizes.pill_gap)
        .padding([between, t.sizes.pill_gap]);

    container(content).width(Fill).into()
}

// The library is built without its own test code here.
#[cfg(test)]
#[path = "../../explorer/src/modules/local/probe.rs"]
mod probe;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn leaving_and_reopening_the_trash_view_leaves_no_watch_behind() {
        use super::probe::instances_watching;

        let trash_dir = std::env::temp_dir().join(format!(
            "skidbladnir-trash-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(trash_dir.join("files")).unwrap();
        std::fs::create_dir(trash_dir.join("info")).unwrap();
        let folders = trash::folders_to_watch(&trash_dir);
        assert_eq!(folders.len(), 2);

        for _ in 0..10 {
            let mut open = Vec::new();
            for folder in &folders {
                let mut messages = watch(&(None, folder.clone()));
                // The first message says that the watch is in place.
                assert!(messages.next().await.is_some());
                open.push(messages);
            }
            drop(open);
        }

        // This runtime has one thread, so each yield lets the watch tasks
        // that are ready run. The count is a safety net, not a delay.
        let left = || -> usize { folders.iter().map(|f| instances_watching(&f.path)).sum() };
        for _ in 0..1000 {
            if left() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(left(), 0);
        std::fs::remove_dir_all(trash_dir).unwrap();
    }

    /// Today's tokens, spelled out once: `sizes.pill_gap` 8,
    /// `sizes.icon_row` 16, `typography.roles.body.size` 13.5,
    /// `typography.roles.secondary.size` 12.5.
    fn name_budget(width: f32) -> usize {
        label_unit_budget(width, 13.5, 8.0, 16.0)
    }

    fn path_budget(width: f32) -> usize {
        label_unit_budget(width, 12.5, 8.0, 16.0)
    }

    #[test]
    fn label_budgets_at_todays_tokens() {
        // 866 px is roughly what this column works out to at the default
        // 1100×720 window, once the window border, the island gaps and the
        // 200 px sidebar are taken out — the trash browser is composed into
        // the same region geometry as the ordinary directory view (see
        // `main.rs::view`'s trash branch), so it is the same measurement
        // `ui::dirview::list`'s own budget test pins against. Representative
        // for pinning arithmetic, not a contract: the runtime budget comes
        // from the measured size, so no chrome token can drift the feature
        // out of true — only this number.
        //
        // available = 866 − 2×8 − 16 − 3×8 − 168 − 104 = 538
        // name: 538 / (13.5 × 0.55) = 72.4 → 72
        // path: 538 / (12.5 × 0.55) = 78.2 → 78
        assert_eq!(name_budget(866.0), 72);
        assert_eq!(path_budget(866.0), 78);
        // The path line is set smaller, so it always buys at least as many
        // units out of the same cell as the name line does.
        assert!(path_budget(866.0) > name_budget(866.0));
    }

    #[test]
    fn label_budgets_widen_with_the_window() {
        // Half a niri column against a full one, and one more widening
        // pair: more width has to buy more label, or the feature does
        // nothing on resize.
        assert!(name_budget(435.0) < name_budget(866.0));
        assert!(name_budget(866.0) < name_budget(1732.0));
        assert!(path_budget(435.0) < path_budget(866.0));
        assert!(path_budget(866.0) < path_budget(1732.0));
    }

    /// One pixel at a time: Restore goes beside the labels, then the date,
    /// neither comes back, and the labels never get narrower.
    #[test]
    fn a_wider_row_never_narrows_the_labels_or_takes_a_column_back() {
        let (mut labels, mut step) = (0.0_f32, 0);
        for width in 0..1400 {
            let list = width as f32;
            let (now, stage) = match row_layout(list, 8.0, 16.0, 200.0) {
                RowLayout::Stacked(labels) => (labels, 0),
                RowLayout::RestoreAtEnd(labels) => (labels, 1),
                // The row less padding, glyph, the two cells and the gaps.
                RowLayout::Columns => (list - 40.0 - 112.0 - 176.0, 2),
            };
            assert!(now >= labels, "{width}: {now} after {labels}");
            assert!(stage >= step, "{width}: {stage} after {step}");
            (labels, step) = (now, stage);
        }
        assert_eq!(step, 2);
    }

    #[test]
    fn label_budgets_never_fall_below_the_floor() {
        // A window squeezed under the two fixed cells drives `available`
        // negative (330 − 16 − 16 − 24 − 168 − 104 = 2, and it only gets
        // worse from there). Upstream saturates that to the floor of 4
        // rather than panicking or computing a budget of 0 — CLAUDE.md's
        // no-panic rule reaching all the way down into layout.
        assert_eq!(name_budget(330.0), 4);
        assert_eq!(name_budget(0.0), 4);
        assert_eq!(name_budget(-50.0), 4);
        assert_eq!(path_budget(-50.0), 4);
    }

    #[test]
    fn a_narrow_trash_column_elides_both_lines() {
        // 435 px of columns, the narrowest the budget is asked about in
        // these tests (a list that narrow is now stacked and not cut).
        //
        // available = 435 − 16 − 16 − 24 − 168 − 104 = 107
        // name: 107 / 7.425 = 14.4 → 14 units
        // path: 107 / 6.875 = 15.5 → 15 units
        let name_units = name_budget(435.0);
        let path_units = path_budget(435.0);
        assert_eq!(name_units, 14);
        assert_eq!(path_units, 15);

        let name = |s: &str| midgard::overflow::truncate(s, name_units);
        let path = |s: &str| midgard::overflow::truncate(s, path_units);

        // The long ASCII name from the on-screen verification tree: 13
        // characters of prefix plus the single `…`.
        assert_eq!(
            name(
                "the-quarterly-financial-report-for-fiscal-year-2026-final-revision-v3-approved-by-the-board-of-directors.txt"
            ),
            "the-quarterly…"
        );
        // Full-width Japanese spends two units per glyph, so the same
        // budget buys six characters instead of thirteen — which is the
        // point: both land at roughly the same pixel width. The seventh is
        // dropped rather than squeezed into the leftover unit, so the
        // result comes in *under* budget, never over.
        assert_eq!(
            name("設定ウィンドウのタイトルはとても長いファイル名です.txt"),
            "設定ウィンド…"
        );
        // A short name is never touched at all — no stray ellipsis on the
        // common case.
        assert_eq!(name("ok.txt"), "ok.txt");

        // The original-path line is the one that overflows first in
        // practice: an absolute path is long by construction.
        assert_eq!(
            path("/home/jordan/Documents/receipts/2026/quarterly-report.pdf"),
            "/home/jordan/D…"
        );
        assert_eq!(
            path("/home/jordan/書類/設定ウィンドウのタイトル.txt"),
            "/home/jordan/…"
        );
        // A path that already fits comes back whole (15 narrow characters
        // is exactly 15 units, and the cap is inclusive).
        assert_eq!(path("/tmp/x/ok.txt"), "/tmp/x/ok.txt");
    }

    #[test]
    fn new_view_starts_empty_and_not_confirming() {
        let view = TrashView::new(true);
        assert!(view.items.is_empty());
        assert!(!view.confirming_empty);
        assert!(!view.loading);
    }

    #[test]
    fn empty_requested_without_confirmation_configured_never_shows_the_strip() {
        let mut view = TrashView::new(false);
        let _ = view.update(Message::EmptyRequested);
        assert!(!view.confirming_empty);
    }

    #[test]
    fn empty_requested_with_confirmation_configured_shows_the_strip() {
        let mut view = TrashView::new(true);
        let _ = view.update(Message::EmptyRequested);
        assert!(view.confirming_empty);
    }

    #[test]
    fn cancelling_the_confirm_strip_clears_it() {
        let mut view = TrashView::new(true);
        let _ = view.update(Message::EmptyRequested);
        let _ = view.update(Message::EmptyCancelClicked);
        assert!(!view.confirming_empty);
    }

    #[test]
    fn confirming_the_strip_clears_it_too() {
        let mut view = TrashView::new(true);
        let _ = view.update(Message::EmptyRequested);
        let _ = view.update(Message::EmptyConfirmClicked);
        assert!(!view.confirming_empty);
    }

    #[test]
    fn only_one_empty_runs_at_a_time() {
        // `Task::units` counts the work a task holds; nothing runs here.
        let mut view = TrashView::new(false);
        assert_eq!(view.update(Message::EmptyRequested).units(), 1);
        assert_eq!(view.update(Message::EmptyRequested).units(), 0);
        let _ = view.update(Message::EmptyResult(Incident::mint(), Ok(Vec::new())));
        assert_eq!(view.update(Message::EmptyRequested).units(), 1);
    }

    #[test]
    fn a_restore_is_about_the_item_whatever_row_it_is_in_by_now() {
        let (mut view, _root, usb, _) = with_disks("rows");
        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        let found = items_on(&usb, &["a", "b"]);
        answer(&mut view, &usb, Ok(found.clone()));
        let press = Message::RestoreRequested(view.items[0].id.clone());
        let pressed = original_name(&view.items[0]);

        // Read again before the click arrives: now the other way round.
        let mut turned = found.clone();
        turned.items.reverse();
        let _ = view.load();
        answer(&mut view, &usb, Ok(turned));
        assert_ne!(original_name(&view.items[0]), pressed);
        assert_eq!(view.file_work(&press), Some((Operation::Restore, pressed)));
        assert_eq!(view.update(press.clone()).units(), 1);

        // Not in the list any more: nothing happens.
        let _ = view.load();
        answer(&mut view, &usb, Ok(DiskTrash::default()));
        assert_eq!(view.file_work(&press), None);
        assert_eq!(view.update(press).units(), 0);
    }

    #[test]
    fn loaded_error_words_the_failure_and_clears_any_previous_items() {
        let mut view = TrashView::new(false);
        let _ = view.update(Message::Loaded(Err(VfsError::PermissionDenied {
            location: "/x".to_owned(),
        })));
        assert!(view.items.is_empty());
        assert!(view.error.is_some());
    }

    #[test]
    fn a_later_successful_load_clears_a_previous_error() {
        let mut view = TrashView::new(false);
        let _ = view.update(Message::Loaded(Err(VfsError::Other {
            message: "x".to_owned(),
        })));
        assert!(view.error.is_some());
        let _ = view.update(Message::Loaded(Ok(Vec::new())));
        assert!(view.error.is_none());
    }

    // ── other disks ─────────────────────────────────────────────────────

    fn mount(topdir: &Path, label: &str) -> Mount {
        Mount {
            label: label.to_owned(),
            mount_point: topdir.to_path_buf(),
            removable: true,
        }
    }

    /// An item listed from the disk at `topdir`. Nothing is on a real disk:
    /// the record and the file are never looked at.
    fn items_on(topdir: &Path, names: &[&str]) -> DiskTrash {
        let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").unwrap());
        let trash = topdir.join(format!(".Trash-{uid}"));
        for (folder, end) in [("files", ""), ("info", ".trashinfo")] {
            std::fs::create_dir_all(trash.join(folder)).unwrap();
            for name in names {
                let contents =
                    format!("[Trash Info]\nPath={name}\nDeletionDate=2026-01-01T00:00:00\n");
                std::fs::write(trash.join(folder).join(format!("{name}{end}")), contents).unwrap();
            }
        }
        trash::list_disk(topdir).unwrap()
    }

    /// A view whose home trash is in a folder of the test's own, that folder,
    /// and two "disks" in it.
    fn with_disks(name: &str) -> (TrashView, crate::test_dir::TestDir, PathBuf, PathBuf) {
        let root = crate::test_dir::TestDir::new(&format!("trashview-{name}"));
        let (usb, nas) = (root.join("usb"), root.join("nas"));
        for disk in [&usb, &nas] {
            std::fs::create_dir_all(disk).unwrap();
        }
        let view = TrashView::new(true).with_home_trash(root.join("Trash"));
        (view, root, usb, nas)
    }

    /// Answers the read of `topdir` that is running.
    fn answer(view: &mut TrashView, topdir: &Path, result: Result<DiskTrash, VfsError>) {
        let disk = view.disks.iter().find(|disk| disk.topdir == topdir);
        let read = disk
            .and_then(|disk| disk.reading)
            .expect("a read is running");
        let _ = view.update(Message::DiskLoaded(topdir.to_path_buf(), read, result));
    }

    fn names(items: &[TrashedItem]) -> Vec<String> {
        let name = |item: &TrashedItem| item.original_path.file_name().unwrap().to_owned();
        items
            .iter()
            .map(|item| name(item).to_string_lossy().into_owned())
            .collect()
    }

    /// Runs a task to its end, feeding every result back into the view. The
    /// clock is not waited for.
    async fn run(view: &mut TrashView, task: Task<Message>) {
        use iced::futures::StreamExt;
        use iced_test::runtime::{Action, task};
        let Some(mut stream) = task::into_stream(task) else {
            return;
        };
        while view.is_loading() || view.emptying {
            if let Some(Action::Output(message)) = stream.next().await
                && let Some(next) = task::into_stream(view.update(message))
            {
                stream = stream.chain(next).boxed();
            }
        }
    }

    #[tokio::test]
    async fn items_on_every_disk_are_listed_restored_and_emptied() {
        let (mut view, root, usb, nas) = with_disks("all");
        items_on(&usb, &["a", "b"]);
        items_on(&nas, &["c"]);
        let home = root.join("h");
        std::fs::write(&home, b"x").unwrap();
        trash::trash_into(&home, &root.join("Trash")).unwrap();

        let task = view.load();
        run(&mut view, task).await;
        assert_eq!(names(&view.items), ["h"], "no disks are known yet");
        let task = view.set_disks(&[mount(&usb, "USB"), mount(&nas, "NAS")], true);
        run(&mut view, task).await;
        let mut shown = names(&view.items);
        shown.sort();
        assert_eq!(shown, ["a", "b", "c", "h"]);
        assert_eq!(names(&view.items)[0], "h", "the home trash is first");

        let index = names(&view.items).iter().position(|name| name == "a");
        trash::restore_or_explain(&view.items[index.unwrap()].id).unwrap();
        assert!(usb.join("a").exists());

        // Something else is thrown away while the question is open.
        let task = view.load();
        run(&mut view, task).await;
        let _ = view.update(Message::EmptyRequested);
        assert_eq!(
            view.empty_question(&str::to_owned),
            "Permanently delete 3 items in the trash? \
             This includes the disks “USB” and “NAS”."
        );
        items_on(&usb, &["late"]);
        let task = view.load();
        run(&mut view, task).await;
        assert!(names(&view.items).contains(&"late".to_owned()));
        let task = view.update(Message::EmptyConfirmClicked);
        run(&mut view, task).await;
        assert_eq!(names(&view.items), ["late"]);
    }

    #[test]
    fn a_disk_that_does_not_answer_is_named_and_holds_up_nothing() {
        let (mut view, _root, usb, nas) = with_disks("silent");
        let found = items_on(&usb, &["a"]);
        let _ = view.set_disks(&[mount(&usb, "USB"), mount(&nas, "NAS")], false);
        assert!(!view.is_loading(), "not read while it isn't showing");
        let _ = view.load();
        let _ = view.update(Message::Loaded(Ok(Vec::new())));
        answer(&mut view, &usb, Ok(found));
        assert_eq!(names(&view.items), ["a"], "shown before the other answers");
        assert!(view.is_loading() && view.notes().is_empty());

        let _ = view.update(Message::PatienceOver(view.reads));
        assert!(!view.is_loading());
        let silent = "The trash of “NAS” is not shown, because the disk doesn't answer.";
        assert_eq!(view.notes(), [silent]);

        // Looking again doesn't start a second read of the silent one: one
        // for the home trash, one for the disk that answers, and the timer.
        assert_eq!(view.load().units(), 3);
        // Its old answer is no good any more; it is read again.
        let _ = view.update(Message::PatienceOver(view.reads));
        let disk = view
            .disks
            .iter()
            .position(|disk| disk.topdir == nas)
            .unwrap();
        let first = view.disks[disk].reading;
        answer(&mut view, &nas, Ok(DiskTrash::default()));
        assert!(view.disks[disk].reading > first);
        let late = items_on(&nas, &["late"]);
        answer(&mut view, &nas, Ok(late));
        assert_eq!(names(&view.items), ["late"]);
        assert!(view.notes().iter().all(|note| note != silent));
    }

    #[test]
    fn a_disk_that_cannot_be_read_says_why_and_the_others_are_shown() {
        let (mut view, _root, usb, nas) = with_disks("unreadable");
        let found = items_on(&usb, &["a"]);
        let _ = view.set_disks(&[mount(&usb, "USB"), mount(&nas, "NAS")], true);
        answer(&mut view, &usb, Ok(found));
        let denied = VfsError::PermissionDenied {
            location: "/nas".to_owned(),
        };
        answer(&mut view, &nas, Err(denied.clone()));
        let _ = view.update(Message::Loaded(Err(denied)));
        assert_eq!(names(&view.items), ["a"]);
        let notes = view.notes();
        assert_eq!(notes.len(), 2);
        assert!(notes[0].starts_with("The trash in your home folder is not shown: "));
        assert!(notes[1].starts_with("The trash of “NAS” is not shown: "));
    }

    #[test]
    fn a_part_of_a_disk_that_cannot_be_read_is_named_beside_the_rest() {
        let (mut view, _root, usb, _) = with_disks("partly");
        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        let mut found = items_on(&usb, &["a"]);
        found.problems = vec![VfsError::Other {
            message: "reason".to_owned(),
        }];
        answer(&mut view, &usb, Ok(found));
        assert_eq!(names(&view.items), ["a"]);
        assert_eq!(
            view.notes(),
            ["Part of the trash of “USB” is not shown: reason."]
        );
        let _ = view.load();
        answer(&mut view, &usb, Ok(DiskTrash::default()));
        assert!(view.notes().is_empty());
    }

    #[test]
    fn the_question_says_everything_only_when_everything_is_listed() {
        const ALL: &str = "Permanently delete everything in the trash?";
        const LISTED: &str = "Permanently delete the 1 item that was listed?";
        let (mut view, root, usb, _) = with_disks("everything");
        let trash = root.join("Trash");
        let throw_away = |name: &str| {
            std::fs::write(root.join(name), b"x").unwrap();
            trash::trash_into(&root.join(name), &trash).unwrap();
        };
        throw_away("h");
        let home = || Message::Loaded(trash::list_from(&trash));
        let denied = || VfsError::PermissionDenied {
            location: "/usb".to_owned(),
        };
        let _ = view.load();
        let _ = view.update(home());
        let _ = view.update(Message::EmptyRequested);
        assert_eq!(view.empty_question(&str::to_owned), ALL);

        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        assert_eq!(view.empty_question(&str::to_owned), LISTED, "being read");
        let _ = view.update(Message::PatienceOver(view.reads));
        assert_eq!(
            view.empty_question(&str::to_owned),
            LISTED,
            "did not answer"
        );
        answer(&mut view, &usb, Err(denied()));
        assert_eq!(view.empty_question(&str::to_owned), LISTED, "can't be read");
        let _ = view.load();
        answer(&mut view, &usb, Ok(DiskTrash::default()));
        assert_eq!(
            view.empty_question(&str::to_owned),
            LISTED,
            "home is being read"
        );
        let _ = view.update(home());
        assert_eq!(view.empty_question(&str::to_owned), ALL, "all answered");
        throw_away("late");
        let _ = view.update(home());
        assert_eq!(
            view.empty_question(&str::to_owned),
            LISTED,
            "one came later"
        );
        let _ = view.update(Message::Loaded(Err(denied())));
        assert_eq!(
            view.empty_question(&str::to_owned),
            LISTED,
            "home can't be read"
        );
        let _ = view.update(Message::EmptyRequested);
        assert_ne!(
            view.empty_question(&str::to_owned),
            ALL,
            "nor when that is asked about"
        );
    }

    #[test]
    fn an_unplugged_disk_takes_its_items_out_and_a_late_answer_changes_nothing() {
        let (mut view, _root, usb, nas) = with_disks("unplugged");
        let (on_usb, on_nas) = (items_on(&usb, &["a"]), items_on(&nas, &["b"]));
        let both = [mount(&usb, "USB"), mount(&nas, "NAS")];
        let _ = view.set_disks(&both, true);
        answer(&mut view, &usb, Ok(on_usb.clone()));
        answer(&mut view, &nas, Ok(on_nas));
        assert_eq!(names(&view.items), ["a", "b"]);
        let _ = view.update(Message::EmptyRequested);

        // The other disk stays as it is, without another read.
        assert_eq!(view.set_disks(&both[1..], true).units(), 0);
        assert_eq!(names(&view.items), ["b"]);
        // The question is still about both; nothing happens to the one away.
        assert!(view.empty_question(&str::to_owned).contains("2 items"));

        // Plugged in, out and in again while a read is running: only the
        // answer to the last read counts.
        let _ = view.set_disks(&both, true);
        let old = view.disks[0].reading.unwrap();
        let _ = view.set_disks(&both[1..], true);
        let _ = view.set_disks(&both, true);
        let _ = view.update(Message::DiskLoaded(usb.clone(), old, Ok(on_usb.clone())));
        assert_eq!(names(&view.items), ["b"]);
        answer(&mut view, &usb, Ok(on_usb));
        assert_eq!(names(&view.items), ["a", "b"]);
    }

    #[test]
    fn a_disk_mounted_twice_shows_its_items_once() {
        let (mut view, root, usb, _) = with_disks("twice");
        // A link to the top folder plays the second mount point.
        let again = root.join("again");
        std::os::unix::fs::symlink(&usb, &again).unwrap();
        items_on(&usb, &["a"]);
        let _ = view.set_disks(&[mount(&usb, "USB"), mount(&again, "USB")], true);
        for topdir in [&usb, &again] {
            answer(&mut view, topdir, trash::list_disk(topdir));
        }
        assert_eq!(names(&view.items), ["a"]);
        // One of the two mounts goes; the item is still reachable.
        let _ = view.set_disks(&[mount(&again, "USB")], true);
        assert_eq!(names(&view.items), ["a"]);
        assert!(view.items[0].original_path.starts_with(&again));
    }

    #[test]
    fn a_disk_nothing_reports_is_read_once_something_was_deleted_from_it() {
        let (mut view, _root, _, nas) = with_disks("noted");
        let found = items_on(&nas, &["a"]);
        view.note_trashed(&found.items[0].id);
        view.note_trashed(&found.items[0].id);
        assert_eq!(view.disks.len(), 1);
        let _ = view.load();
        answer(&mut view, &nas, Ok(found));
        assert_eq!(names(&view.items), ["a"]);
        let _ = view.update(Message::EmptyRequested);
        assert_eq!(
            view.empty_question(&str::to_owned),
            "Permanently delete 1 item in the trash? This includes the disk “nas”."
        );
    }

    #[test]
    fn the_question_names_one_disk_and_counts_the_rest() {
        let (mut view, root, ..) = with_disks("many");
        let mut mounts = Vec::new();
        for n in 0..3 {
            let topdir = root.join(format!("disk{n}"));
            items_on(&topdir, &["x"]);
            mounts.push(mount(&topdir, &format!("D{n}")));
        }
        let _ = view.set_disks(&mounts, true);
        for mount in &mounts {
            let found = trash::list_disk(&mount.mount_point);
            answer(&mut view, &mount.mount_point, found);
        }
        let _ = view.update(Message::EmptyRequested);
        assert_eq!(
            view.empty_question(&str::to_owned),
            "Permanently delete 3 items in the trash? This includes the disk “D0” and 2 others."
        );
    }

    #[test]
    fn a_disk_name_cannot_disguise_the_question() {
        let (mut view, root, usb, _) = with_disks("disguised");
        let found = items_on(&usb, &["x"]);
        let _ = view.set_disks(&[mount(&usb, "a\u{202e}b\nc")], true);
        answer(&mut view, &usb, Ok(found));
        let _ = view.update(Message::EmptyRequested);
        let question = view.empty_question(&str::to_owned);
        assert!(question.contains("“a\u{fffd}b\u{fffd}c”"), "{question}");

        // A disk only a delete told about is named after its folder.
        let topdir = root.join("d\u{202e}e");
        let found = items_on(&topdir, &["y"]);
        view.note_trashed(&found.items[0].id);
        let noted = view.disks.iter().find(|disk| disk.topdir == topdir);
        assert_eq!(noted.map(|disk| disk.name.as_str()), Some("d\u{fffd}e"));
    }

    #[test]
    fn a_long_disk_name_is_cut_between_whole_characters() {
        // A joined emoji and a letter with an accent of its own, wherever
        // in the name the cut falls.
        for part in [
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "e\u{301}\u{302}",
        ] {
            for before in 0..40 {
                let label = format!("{}{part}{}", "a".repeat(before), "b".repeat(39 - before));
                let shown = disk_name(OsStr::new(&label));
                assert!(shown.contains('\u{2026}'), "{shown:?} is not cut");
                let pieces = |c: char| shown.matches(c).count();
                let whole = shown.matches(part).count();
                for c in part.chars().filter(|c| *c != '\u{200d}') {
                    assert_eq!(pieces(c), whole, "{before}: {shown:?}");
                }
            }
        }
    }

    #[test]
    fn a_reason_in_a_note_cannot_disguise_it() {
        let (mut view, _root, usb, _) = with_disks("reason");
        let (usb_disk, nas) = (mount(&usb, "USB"), _root.join("nas"));
        let _ = view.set_disks(&[usb_disk, mount(&nas, "NAS")], true);
        // The home trash's note shows only above a list with something in it.
        answer(&mut view, &nas, Ok(items_on(&nas, &["y"])));
        let hostile = || VfsError::Other {
            message: "no\u{202e}gpj\nhere".to_owned(),
        };
        answer(&mut view, &usb, Err(hostile()));
        let _ = view.update(Message::Loaded(Err(hostile())));
        let notes = view.notes();
        assert_eq!(notes.len(), 2);
        for note in notes {
            assert!(note.contains("no\u{fffd}gpj\u{fffd}here"), "{note:?}");
        }
    }

    /// The question as drawn, names and all, beside its buttons. The layout
    /// in narrower windows is tested in `app::empty_question_tests`.
    #[test]
    fn the_empty_question_shows_unusual_disk_names_in_a_narrow_window() {
        let (mut view, _root, usb, nas) = with_disks("narrow-question");
        let flag = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
        let mounts = [mount(&usb, flag), mount(&nas, "a\u{202e}b\nc")];
        let found = [items_on(&usb, &["x"]), items_on(&nas, &["y"])];
        let _ = view.set_disks(&mounts, true);
        for (disk, found) in [&usb, &nas].into_iter().zip(found) {
            answer(&mut view, disk, Ok(found));
        }
        let _ = view.update(Message::EmptyRequested);
        let question = view.empty_question(&str::to_owned);
        for name in [flag, "a\u{fffd}b\u{fffd}c"] {
            assert!(question.contains(&format!("“{name}”")), "{question:?}");
        }
        let theme = Theme::classic(midgard::theme::Mode::Light);
        for width in [600.0, 700.0, 900.0] {
            let size = iced::Size::new(width, 400.0);
            let mut ui =
                iced_test::Simulator::with_size(iced::Settings::default(), size, view.view(&theme));
            let words = ui.find(question.as_str()).expect("the question, whole");
            let cancel = ui.find(tr!("action-cancel").as_str()).expect("Cancel");
            let (words, cancel) = (words.bounds(), cancel.bounds());
            assert!(words.width > 200.0, "{width}: {words:?}");
            assert!(words.x >= 0.0 && words.y >= 0.0, "{width}: {words:?}");
            assert!(words.x + words.width <= cancel.x, "{width}: {words:?}");
            assert!(words.y + words.height <= size.height, "{width}: {words:?}");
        }
    }

    /// The "really empty the trash?" strip replaces the toolbar above the
    /// list; the list keeps its place through asking and cancelling.
    #[test]
    fn asking_to_empty_and_cancelling_leaves_the_list_where_it_was() {
        use iced::advanced::renderer::Headless;
        use iced::advanced::widget::operation::{Operation, Scrollable};
        use iced::futures::FutureExt;
        use iced::{Event, Pixels, Point, Rectangle, Size, Vector, mouse};
        use iced_test::runtime::user_interface::{Cache, UserInterface};

        struct Offsets(Vec<f32>);
        impl Operation for Offsets {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn scrollable(
                &mut self,
                _id: Option<&iced::advanced::widget::Id>,
                _bounds: Rectangle,
                _content_bounds: Rectangle,
                translation: Vector,
                _state: &mut dyn Scrollable,
            ) {
                self.0.push(translation.y);
            }
        }

        // One real item, trashed into a folder of the test's own.
        let root = crate::test_dir::TestDir::new("trashview-scroll");
        std::fs::write(root.join("a.txt"), b"x").expect("a file");
        let id = trash::trash_into(&root.join("a.txt"), &root.join("Trash")).expect("trashed");
        let item = TrashedItem {
            id,
            original_path: root.join("a.txt"),
            deletion_date: "2026-01-01T00:00:00".to_owned(),
            kind: EntryKind::File,
            is_symlink: false,
            size: 1,
        };
        let mut view = TrashView::new(true);
        let _ = view.update(Message::Loaded(Ok(vec![item; 100])));

        let theme = Theme::classic(midgard::theme::Mode::Light);
        let font = midgard::convert::ui_font(&theme);
        let mut renderer = <iced::Renderer as Headless>::new(font, Pixels(16.0), Some("tiny-skia"))
            .now_or_never()
            .flatten()
            .expect("the software renderer needs no device");
        let mut cache = Cache::new();
        // Builds the view over the kept widget state, scrolls it by `wheel`
        // and says where its scrollables are.
        let mut frame = |view: &TrashView, wheel: f32| {
            let mut ui = UserInterface::build(
                view.view(&theme),
                Size::new(800.0, 600.0),
                std::mem::take(&mut cache),
                &mut renderer,
            );
            let scroll = Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: wheel },
            });
            let _ = ui.update(
                &[scroll],
                mouse::Cursor::Available(Point::new(400.0, 300.0)),
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Vec::new(),
            );
            let mut offsets = Offsets(Vec::new());
            ui.operate(&renderer, &mut offsets);
            cache = ui.into_cache();
            // The list is the last; the question above it has its own.
            offsets.0.last().copied()
        };

        let before = frame(&view, -500.0);
        assert_eq!(before, Some(500.0));
        let _ = view.update(Message::EmptyRequested);
        assert!(view.confirming_empty);
        assert_eq!(frame(&view, 0.0), before, "while asking");
        let _ = view.update(Message::EmptyCancelClicked);
        assert_eq!(frame(&view, 0.0), before, "after Cancel");
    }

    // ── keeping the list up to date ─────────────────────────────────────

    /// The next message of a watch, which must come.
    async fn next_change(changes: &mut BoxStream<'static, Message>) -> Option<Message> {
        tokio::time::timeout(Duration::from_secs(20), changes.next())
            .await
            .expect("the watch says something")
    }

    #[tokio::test]
    async fn what_another_program_does_to_the_trash_shows_in_the_list() {
        let (mut view, root, usb, _) = with_disks("watched");
        let trash = root.join("Trash");
        let throw_away = |name: &str| {
            std::fs::write(root.join(name), b"x").unwrap();
            trash::trash_into(&root.join(name), &trash).unwrap()
        };
        throw_away("first");
        items_on(&usb, &["a"]);
        let _ = view.set_disks(&[mount(&usb, "USB")], false);
        let task = view.load();
        run(&mut view, task).await;
        while view.disks[0].reading.is_some() {
            answer(&mut view, &usb, trash::list_disk(&usb));
        }
        assert_eq!(names(&view.items), ["first", "a"]);

        let watched = view.watched();
        let of = |topdir: Option<&Path>| {
            let found = watched
                .iter()
                .find(|(disk, folder)| disk.as_deref() == topdir && folder.path.ends_with("files"));
            found.expect("its `files` folder is watched")
        };
        assert_eq!(watched.len(), 4, "`files` and `info` of both");

        // The home trash. The first message says the watch is in place.
        let mut home = watch(of(None));
        assert!(matches!(
            next_change(&mut home).await,
            Some(Message::Changed(None))
        ));
        let late = throw_away("late");
        let change = next_change(&mut home).await.expect("a change");
        let task = view.update(change);
        run(&mut view, task).await;
        assert_eq!(view.items.len(), 3);

        // Taken out again, as by another program's restore.
        trash::restore(&late).unwrap();
        let change = next_change(&mut home).await.expect("a change");
        let task = view.update(change);
        run(&mut view, task).await;
        assert_eq!(names(&view.items), ["first", "a"]);

        // The other disk.
        let mut disk = watch(of(Some(&usb)));
        let _ = next_change(&mut disk).await;
        items_on(&usb, &["b"]);
        let change = next_change(&mut disk).await.expect("a change");
        assert!(matches!(&change, Message::Changed(Some(topdir)) if *topdir == usb));
        let _ = view.update(change);
        answer(&mut view, &usb, trash::list_disk(&usb));
        assert_eq!(view.items.len(), 3);
    }

    #[tokio::test]
    async fn a_watched_folder_that_is_removed_is_reported_and_then_left_alone() {
        let (mut view, root, _, _) = with_disks("removed");
        // Empty folders: removing them reports no file, only the end.
        let make = || {
            for half in ["files", "info"] {
                std::fs::create_dir_all(root.join("Trash").join(half)).unwrap();
            }
        };
        make();
        let task = view.load();
        run(&mut view, task).await;
        let watched = view.watched();
        let mut changes: Vec<_> = watched.iter().map(watch).collect();
        for changes in &mut changes {
            let _ = next_change(changes).await;
        }

        std::fs::remove_dir_all(root.join("Trash")).unwrap();
        for mut changes in changes {
            // However many messages, the last one is followed by the end.
            assert!(next_change(&mut changes).await.is_some());
            while next_change(&mut changes).await.is_some() {}
        }
        let task = view.load();
        run(&mut view, task).await;
        assert_eq!(view.watched(), Vec::new(), "nothing is there to watch");

        // Made again, they are other folders, so they get a new watch.
        make();
        let task = view.load();
        run(&mut view, task).await;
        assert_eq!(view.watched().len(), 2);
        assert_ne!(view.watched(), watched);
    }

    // ── a disk that is unmounted and mounted again ──────────────────────

    /// The disk at `usb`, played by folders: nothing is mounted. The mount
    /// table is a file of the test's own.
    struct Stick {
        usb: PathBuf,
        /// Where the disk's content is while it is not mounted.
        away: PathBuf,
        table: PathBuf,
    }

    impl Stick {
        const SYSTEM: &str = "25 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw\n";

        fn new(root: &Path, usb: &Path) -> Self {
            let stick = Stick {
                usb: usb.to_path_buf(),
                away: root.join("away"),
                table: root.join("mountinfo"),
            };
            stick.say_mounted(true);
            stick
        }

        fn say_mounted(&self, mounted: bool) {
            let mut table = Self::SYSTEM.to_owned();
            if mounted {
                let at = self.usb.display();
                table += &format!("90 25 8:17 / {at} rw shared:2 - ext4 /dev/sdb1 rw\n");
            }
            std::fs::write(&self.table, table).unwrap();
        }

        /// The folder of the mount point as root makes it.
        fn closed_folder(&self) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir(&self.usb).unwrap();
            let closed = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&self.usb, closed).unwrap();
        }

        /// The disk goes; its folder is still there.
        fn take_disk_off(&self) {
            std::fs::rename(&self.usb, &self.away).unwrap();
            self.closed_folder();
            self.say_mounted(false);
        }

        fn remove_folder(&self) {
            std::fs::remove_dir(&self.usb).unwrap();
        }

        /// The disk appears over its folder.
        fn put_disk_on(&self) {
            self.remove_folder();
            std::fs::rename(&self.away, &self.usb).unwrap();
            self.say_mounted(true);
        }
    }

    /// Answers every read of a disk that is running, from the real folders.
    fn answer_reads(view: &mut TrashView) {
        while let Some(disk) = view.disks.iter().find(|disk| disk.reading.is_some()) {
            let topdir = disk.topdir.clone();
            answer(view, &topdir, trash::list_disk(&topdir));
        }
    }

    /// A view showing item "a" of the stick, which only this window's own
    /// delete told it about: no disk service.
    fn with_stick(name: &str) -> (TrashView, crate::test_dir::TestDir, Stick) {
        let (view, root, usb, _) = with_disks(name);
        let stick = Stick::new(&root, &usb);
        let mut view = view.with_mount_table(stick.table.clone());
        let found = items_on(&usb, &["a"]);
        view.note_trashed(&found.items[0].id);
        let _ = view.load();
        let _ = view.update(Message::Loaded(Ok(Vec::new())));
        answer_reads(&mut view);
        assert_eq!(names(&view.items), ["a"]);
        (view, root, stick)
    }

    fn send(view: &mut TrashView, message: Message) {
        let _ = view.update(message);
        answer_reads(view);
    }

    fn assert_away(view: &TrashView) {
        assert!(view.items.is_empty(), "{:?}", names(&view.items));
        assert_eq!(view.notes(), Vec::<String>::new());
    }

    /// The end of the watches and the change of the mount table can come in
    /// either order, and while the folder is there or after it has gone.
    #[test]
    fn a_disk_that_is_unmounted_and_mounted_again_is_listed_again() {
        for order in ["watch, table", "table, watch"] {
            for folder_lingers in [true, false] {
                let case = format!("{order}, lingers: {folder_lingers}");
                let (mut view, _root, stick) = with_stick("remount");
                stick.take_disk_off();
                if !folder_lingers {
                    stick.remove_folder();
                }
                let watch = Message::Changed(Some(stick.usb.clone()));
                let mut events = [watch, Message::MountsChanged];
                if order == "table, watch" {
                    events.reverse();
                }
                for event in events {
                    send(&mut view, event);
                }
                assert_away(&view);
                assert_eq!(view.watched(), Vec::new(), "{case}");
                if folder_lingers {
                    stick.remove_folder();
                }

                // Mounted again: the folder first, the disk over it.
                stick.closed_folder();
                send(&mut view, Message::MountsChanged);
                assert_away(&view);
                stick.put_disk_on();
                send(&mut view, Message::MountsChanged);
                assert_eq!(names(&view.items), ["a"], "{case}");
                assert_eq!(view.watched().len(), 2, "{case}");
                assert_eq!(view.notes(), Vec::<String>::new(), "{case}");
            }
        }
    }

    /// A read that started before the disk went, or while its folder was
    /// closed, can answer at any time after.
    #[test]
    fn a_read_from_before_the_disk_went_does_not_bring_back_what_it_found() {
        let (mut view, _root, stick) = with_stick("late");
        let found = trash::list_disk(&stick.usb);
        let _ = view.update(Message::Changed(Some(stick.usb.clone())));
        stick.take_disk_off();
        let _ = view.update(Message::MountsChanged);
        answer(&mut view, &stick.usb, found);
        answer_reads(&mut view);
        assert_away(&view);
        stick.put_disk_on();
    }

    /// Opened again after the disk was taken off and before it is back.
    #[test]
    fn opening_the_trash_while_the_disk_is_away_says_nothing() {
        let (mut view, _root, stick) = with_stick("opened");
        stick.take_disk_off();
        let _ = view.load();
        let _ = view.update(Message::Loaded(Ok(Vec::new())));
        answer_reads(&mut view);
        assert_away(&view);
        stick.put_disk_on();
        send(&mut view, Message::MountsChanged);
        assert_eq!(names(&view.items), ["a"]);
    }

    /// With the disk service too: it may report nothing when a disk goes and
    /// comes back quickly.
    #[test]
    fn a_disk_of_the_disk_service_is_read_again_when_its_mount_changes() {
        let (mut view, _root, stick) = with_stick("service");
        let _ = view.set_disks(&[mount(&stick.usb, "USB")], true);
        answer_reads(&mut view);
        assert_eq!(
            view.update(Message::MountsChanged).units(),
            0,
            "nothing of its mount changed"
        );
        stick.take_disk_off();
        send(&mut view, Message::MountsChanged);
        assert_away(&view);
        stick.put_disk_on();
        send(&mut view, Message::MountsChanged);
        assert_eq!(names(&view.items), ["a"]);
    }

    #[test]
    fn a_disk_that_comes_back_while_emptying_is_asked_adds_nothing_to_it() {
        let (mut view, _root, stick) = with_stick("asked");
        stick.take_disk_off();
        send(&mut view, Message::MountsChanged);
        let _ = view.update(Message::EmptyRequested);
        stick.put_disk_on();
        send(&mut view, Message::MountsChanged);
        assert_eq!(names(&view.items), ["a"]);
        assert!(view.asked.is_empty());
    }

    #[test]
    fn changes_during_a_read_of_the_home_trash_lead_to_one_more_read() {
        let mut view = TrashView::new(true);
        assert_eq!(view.load().units(), 1);
        assert_eq!(view.update(Message::Changed(None)).units(), 0);
        assert_eq!(view.update(Message::Changed(None)).units(), 0);
        assert_eq!(view.update(Message::Loaded(Ok(Vec::new()))).units(), 1);
        assert!(view.is_loading(), "the newer list is on its way");
        assert_eq!(view.update(Message::Loaded(Ok(Vec::new()))).units(), 0);
        assert!(!view.is_loading());
    }

    /// A new watch reads the trash once. Dropping the watch of a slow disk
    /// and setting it up again after each late answer would read it for ever.
    #[test]
    fn a_disk_that_is_slow_to_answer_keeps_its_watch() {
        let (mut view, _root, usb, _) = with_disks("slow");
        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        answer(&mut view, &usb, Ok(items_on(&usb, &["a"])));
        let watched = view.watched();
        assert_eq!(watched.len(), 2);
        let _ = view.update(Message::Changed(Some(usb.clone())));
        let _ = view.update(Message::PatienceOver(view.reads));
        assert_eq!(view.watched(), watched);
    }

    /// Or a disk that keeps changing would never be shown.
    #[test]
    fn what_a_read_of_a_disk_found_is_shown_although_it_changed_meanwhile() {
        let (mut view, _root, usb, _) = with_disks("changing");
        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        let changed = || Message::Changed(Some(usb.clone()));
        assert_eq!(view.update(changed()).units(), 0, "one read at a time");
        assert_eq!(view.update(changed()).units(), 0);
        answer(&mut view, &usb, Ok(items_on(&usb, &["a"])));
        assert_eq!(names(&view.items), ["a"]);
        let newer = view.disks[0].reading.expect("it is read once more");
        answer(&mut view, &usb, Ok(DiskTrash::default()));
        assert!(view.items.is_empty());
        assert_eq!(view.disks[0].reading, None, "{newer}: and only once");
    }

    #[test]
    fn an_older_read_of_the_home_trash_never_replaces_a_newer_one() {
        let mut view = TrashView::new(true);
        let _ = view.load();
        let old = view.home_reads;
        assert_eq!(view.load().units(), 1);
        let denied = VfsError::PermissionDenied {
            location: "/x".to_owned(),
        };
        let _ = view.update(Message::HomeRead(
            view.home_reads,
            Vec::new(),
            Ok(Vec::new()),
        ));
        let _ = view.update(Message::HomeRead(old, Vec::new(), Err(denied)));
        assert!(view.error.is_none() && !view.is_loading());
    }

    #[test]
    fn empty_asked_while_the_list_is_being_read_is_about_the_listed_items() {
        let (mut view, _root, usb, _) = with_disks("reading");
        let _ = view.set_disks(&[mount(&usb, "USB")], true);
        answer(&mut view, &usb, Ok(items_on(&usb, &["a"])));
        let _ = view.update(Message::Changed(Some(usb.clone())));
        let _ = view.update(Message::EmptyRequested);

        answer(&mut view, &usb, Ok(items_on(&usb, &["a", "late"])));
        assert_eq!(view.items.len(), 2);
        assert_eq!(names(&view.asked), ["a"]);
        assert_eq!(
            view.empty_question(&str::to_owned),
            "Permanently delete 1 item in the trash? This includes the disk “USB”."
        );
    }
}
