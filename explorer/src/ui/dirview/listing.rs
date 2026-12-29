//! Row order and filtering: `recompute_visible` (hidden filter + sort into
//! `visible`), the dotfile check, and the sort-column header click.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::fs::sort;
use crate::options::SortKey;

use super::{DirectoryView, Event, Message};

impl DirectoryView {
    /// `update`'s `Message::HeaderClicked` arm, moved here verbatim.
    pub(super) fn on_header_clicked(&mut self, key: SortKey) -> (Task<Message>, Option<Event>) {
        if self.sort == key {
            self.sort_descending = !self.sort_descending;
        } else {
            self.sort = key;
            self.sort_descending = false;
        }
        self.recompute_visible();
        (Task::none(), self.thumbnail_event())
    }

    /// Rebuild `visible` from `entries` (hidden-filtered, sorted).
    ///
    /// This is also where the rule "only a row on screen can be selected"
    /// lives, so it holds for every way a row can go: hidden, removed,
    /// renamed, or missing from a new listing. The selection drops such
    /// names, and the cursor and Shift anchor follow their *entry* to its
    /// new row. If the cursor's entry is gone, the cursor goes to the
    /// nearest row that survived; if the anchor's is, the anchor joins the
    /// cursor. A view that never had a cursor stays without one (`None`)
    /// rather than inventing row 0: the very first arrow-key press does
    /// that (see `current_cursor_or_before_start`).
    pub(super) fn recompute_visible(&mut self) {
        // Row indices are about to shift — a recorded half-of-a-double
        // -click must not pair with a fresh click on whatever entry now
        // occupies that index (see `last_click`'s doc comment).
        self.last_click = None;
        self.rows_revision = self.rows_revision.wrapping_add(1);
        // The rows on screen are about to change: the status bar's
        // selection totals count only visible rows (see `summary.rs`).
        self.summary.mark_visible_changed();
        let mut visible: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.show_hidden || !is_hidden(entry))
            .map(|(i, _)| i)
            .collect();
        let (key, descending) = (self.sort, self.sort_descending);
        visible.sort_by(|&a, &b| match (self.entries.get(a), self.entries.get(b)) {
            (Some(entry_a), Some(entry_b)) => sort::compare(entry_a, entry_b, key, descending),
            // Unreachable in practice — `a`/`b` are always indices this
            // same `entries` produced via `enumerate()` above — but a
            // missing entry degrades to "leave them where they were"
            // rather than a panic.
            _ => std::cmp::Ordering::Equal,
        });
        self.visible = visible;

        self.follow_rows();
    }

    /// Moves the selection, cursor and anchor from the old rows (`shown`)
    /// to the new ones. `shown` holds names because `entries` may already
    /// have changed, which leaves the old `visible` indices pointing at
    /// the wrong files.
    fn follow_rows(&mut self) {
        let names: Vec<OsString> = self
            .visible
            .iter()
            .filter_map(|&i| self.entries.get(i).map(|entry| entry.name.clone()))
            .collect();
        let rows: HashMap<&OsStr, usize> = names
            .iter()
            .enumerate()
            .map(|(row, name)| (name.as_os_str(), row))
            .collect();
        self.selection.retain(|name| rows.contains_key(name));

        // Where the entry that was on `old` is now, if it is still shown.
        let now_at = |old: usize| {
            let name = self.shown.get(old)?;
            rows.get(name.as_os_str()).copied()
        };
        // The cursor's item is gone, so the row it goes to is not one the
        // person chose. After a change of folder `shown` is empty, and no
        // item counts as gone.
        let gone = self.selection.cursor().is_some_and(|old| {
            self.shown
                .get(old)
                .is_some_and(|name| !rows.contains_key(name.as_os_str()))
        });
        // Nor does a mark on a name of a running batch move to a neighbour.
        let sure = |old: &usize| {
            !self
                .shown
                .get(*old)
                .is_some_and(|name| self.is_unsure(name))
        };
        let cursor = self.selection.cursor().filter(sure).and_then(|old| {
            now_at(old)
                // Outwards from the old row, the one below first.
                .or_else(|| {
                    (1..self.shown.len()).find_map(|distance| {
                        now_at(old + distance)
                            .or_else(|| old.checked_sub(distance).and_then(now_at))
                    })
                })
                // Nothing survived (or the folder changed): the first row.
                .or((!names.is_empty()).then_some(0))
        });
        let anchor = self
            .selection
            .anchor()
            .filter(sure)
            .and_then(|old| now_at(old).or(cursor));
        self.selection.set_cursor(cursor);
        self.selection.set_anchor(anchor);
        if self.shown.is_empty() {
            self.selection.forget_stray();
        } else if gone && let Some(name) = cursor.and_then(|row| names.get(row)) {
            self.selection.stray_to(name.clone());
        }
        self.shown = names;
    }
}

/// `entries[i].name` starts with a dot — the one place `DirectoryView`
/// checks a name's bytes directly rather than going through
/// `display_name`, since a leading-dot check doesn't need a valid string
/// (a non-UTF-8 name can still start with an ASCII `.`).
pub(super) fn is_hidden(entry: &FileEntry) -> bool {
    is_hidden_name(&entry.name)
}

pub(super) fn is_hidden_name(name: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    name.as_bytes().first() == Some(&b'.')
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::action::Action;
    use crate::core::vfs::Location;

    #[test]
    fn listing_sorts_dirs_first_and_hides_dotfiles_by_default() {
        let view = listed_view(vec![file("b.txt"), dir("zzz"), file(".hidden")]);
        let names: Vec<_> = view
            .visible
            .iter()
            .map(|&i| view.entries[i].display_name().into_owned())
            .collect();
        assert_eq!(names, vec!["zzz", "b.txt"]);
    }

    #[test]
    fn toggling_hidden_reveals_dotfiles() {
        let mut view = listed_view(vec![file(".hidden"), file("visible.txt")]);
        let (_, event) = view.apply_action_for_test(Action::ToggleHidden);
        assert!(event.is_none());
        assert_eq!(view.visible.len(), 2);
    }

    #[test]
    fn header_click_sorts_then_toggles_direction_on_second_click() {
        // Start sorted by Size (not the default) so the *first* Name click
        // below is a genuine "switch column" (always ascending), and the
        // second is the same-column click that toggles direction.
        let mut cfg = config();
        cfg.sort = SortKey::Size;
        let mut view = DirectoryView::new(Location::local("/home"), &cfg);
        let _ = view.update(Message::Listed(
            Location::local("/home"),
            Ok(vec![file("b"), file("a")]),
        ));

        let _ = view.update(Message::HeaderClicked(SortKey::Name));
        assert_eq!(view.sort, SortKey::Name);
        assert!(!view.sort_descending);
        let first_pass: Vec<_> = view
            .visible
            .iter()
            .filter_map(|&i| view.entries.get(i))
            .map(|e| e.display_name().into_owned())
            .collect();
        assert_eq!(first_pass, vec!["a", "b"]);

        let _ = view.update(Message::HeaderClicked(SortKey::Name));
        assert!(view.sort_descending);
        let second_pass: Vec<_> = view
            .visible
            .iter()
            .filter_map(|&i| view.entries.get(i))
            .map(|e| e.display_name().into_owned())
            .collect();
        assert_eq!(second_pass, vec!["b", "a"]);
    }

    // ── a row that leaves the view is no longer selected ────────────────

    fn relist(view: &mut DirectoryView, entries: Vec<FileEntry>) {
        let _ = view.update(Message::Listed(Location::local("/home"), Ok(entries)));
    }

    /// Rows with hidden files shown: `.a`, `.b`, `c`, `d`.
    fn with_hidden_shown() -> DirectoryView {
        let mut view = listed_view(vec![file(".a"), file(".b"), file("c"), file("d")]);
        act(&mut view, Action::ToggleHidden);
        view
    }

    #[test]
    fn hiding_files_deselects_them_and_delete_leaves_them_alone() {
        let mut view = with_hidden_shown();
        act(&mut view, Action::SelectAll);
        act(&mut view, Action::ToggleHidden);
        assert_eq!(selected(&view), ["c", "d"]);
        assert_eq!(view.summary().selection.count(), 2);

        let (_, event) = view.apply_action_for_test(Action::Delete);
        let Some(Event::DeleteRequested(mut targets, _)) = event else {
            panic!("expected DeleteRequested, got {event:?}");
        };
        targets.sort_by_key(ToString::to_string);
        assert_eq!(
            targets,
            [Location::local("/home/c"), Location::local("/home/d")]
        );

        // Showing them again does not bring the selection back.
        act(&mut view, Action::ToggleHidden);
        assert_eq!(selected(&view), ["c", "d"]);
    }

    #[test]
    fn hiding_the_cursor_row_moves_the_cursor_to_the_nearest_row() {
        let mut view = with_hidden_shown();
        act(&mut view, Action::MoveCursorDown); // ".a"
        act(&mut view, Action::ToggleHidden);
        assert_eq!(cursor_name(&view).as_deref(), Some("c"));
        assert!(selected(&view).is_empty());
    }

    #[test]
    fn enter_opens_nothing_on_the_row_the_cursor_moved_to_from_a_hidden_file() {
        let mut view = with_hidden_shown();
        act(&mut view, Action::MoveCursorDown); // ".a"
        act(&mut view, Action::ToggleHidden);
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(event.is_none(), "{event:?}");

        act(&mut view, Action::MoveCursorDown); // the person's own row
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(matches!(event, Some(Event::Activated(_))), "{event:?}");
    }

    #[test]
    fn the_nearest_row_can_be_above_the_cursor() {
        let mut view = listed_view(vec![file("a"), file("b"), file("c"), file("d")]);
        for _ in 0..3 {
            act(&mut view, Action::MoveCursorDown); // ends on "c"
        }
        relist(&mut view, vec![file("a"), file("b")]);
        assert_eq!(cursor_name(&view).as_deref(), Some("b"));
    }

    #[test]
    fn a_list_emptied_by_hiding_has_no_cursor() {
        let mut view = listed_view(vec![file(".a")]);
        act(&mut view, Action::ToggleHidden);
        act(&mut view, Action::MoveCursorDown);
        act(&mut view, Action::ToggleHidden);
        assert_eq!(view.selection.cursor(), None);
        assert_eq!(view.selection.anchor(), None);
        assert!(selected(&view).is_empty());
    }

    #[test]
    fn a_shift_range_starts_from_the_moved_cursor_when_the_anchor_is_hidden() {
        let mut view = with_hidden_shown();
        act(&mut view, Action::MoveCursorDown); // anchor on ".a"
        act(&mut view, Action::ToggleHidden); // cursor to "c"
        act(&mut view, Action::ExtendSelectionDown);
        assert_eq!(selected(&view), ["c", "d"]);
    }

    #[test]
    fn the_shift_anchor_follows_its_file_when_rows_above_it_are_hidden() {
        let mut view = with_hidden_shown();
        for _ in 0..3 {
            act(&mut view, Action::MoveCursorDown); // anchor on "c"
        }
        act(&mut view, Action::ToggleHidden);
        act(&mut view, Action::ExtendSelectionDown);
        assert_eq!(selected(&view), ["c", "d"]);
    }

    #[test]
    fn a_refresh_deselects_files_that_are_gone() {
        let mut view = listed_view(vec![file("a"), file("b"), file("c"), file("d")]);
        act(&mut view, Action::SelectAll);
        relist(&mut view, vec![file("a"), file("d")]);
        assert_eq!(selected(&view), ["a", "d"]);
        // A file that comes back is not selected again.
        relist(&mut view, vec![file("a"), file("b"), file("d")]);
        assert_eq!(selected(&view), ["a", "d"]);
    }

    /// The cursor moves to a neighbour of a file that goes, and Enter must
    /// not open what the person never pointed at.
    #[test]
    fn enter_opens_no_neighbour_of_a_deleted_file() {
        let mut view = listed_view(vec![file("a"), file("b")]);
        act(&mut view, Action::MoveCursorDown);
        relist(&mut view, vec![file("b")]);
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(event.is_none(), "{event:?}");

        // Once the person moves, the row is theirs.
        act(&mut view, Action::MoveCursorDown);
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(matches!(event, Some(Event::Activated(_))), "{event:?}");
    }

    /// A rename moves the neighbour, and the cursor with it: it is still a
    /// row the person never pointed at.
    #[test]
    fn a_renamed_neighbour_of_a_deleted_file_is_still_not_opened() {
        let mut view = listed_view(vec![file("a"), file("b"), file("c")]);
        act(&mut view, Action::MoveCursorDown);
        relist(&mut view, vec![file("b"), file("c")]);
        let _ = view.update(Message::Watch(vec![crate::core::vfs::DirEvent::Renamed {
            from: "b".into(),
            to: "z".into(),
        }]));
        assert_eq!(cursor_name(&view).as_deref(), Some("z"));
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(event.is_none(), "{event:?}");
    }

    /// The same when this program's own file work did the renaming.
    #[test]
    fn file_work_that_renames_the_neighbour_does_not_make_it_the_persons() {
        let mut view = listed_view(vec![file("a"), file("b"), file("c")]);
        act(&mut view, Action::MoveCursorDown);
        relist(&mut view, vec![file("b"), file("c")]);
        view.note_work_start();
        let renamed = [("b".into(), "z".into())];
        let _ = view.follow_work(&renamed, &super::super::Replaced::Names(Vec::new()));
        assert_eq!(cursor_name(&view).as_deref(), Some("z"));
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(event.is_none(), "{event:?}");
    }

    /// Nothing was lost by going elsewhere: the first row can be opened.
    #[test]
    fn enter_still_opens_the_first_row_of_the_next_folder() {
        let mut view = listed_view(vec![file("a"), file("b")]);
        act(&mut view, Action::MoveCursorDown);
        relist(&mut view, vec![file("b")]);
        let next = Location::local("/next");
        let _ = view.navigate(next.clone());
        let _ = view.update(Message::Listed(next, Ok(vec![file("b")])));
        let (_, event) = view.apply_action_for_test(Action::Descend);
        assert!(matches!(event, Some(Event::Activated(_))), "{event:?}");
    }

    #[test]
    fn a_failed_listing_leaves_nothing_selected() {
        let mut view = listed_view(vec![file("a")]);
        act(&mut view, Action::SelectAll);
        let error = crate::core::vfs::VfsError::Other {
            message: "gone".to_string(),
        };
        let _ = view.update(Message::Listed(Location::local("/home"), Err(error)));
        assert!(selected(&view).is_empty());
        assert_eq!(view.selection.cursor(), None);
    }
}
