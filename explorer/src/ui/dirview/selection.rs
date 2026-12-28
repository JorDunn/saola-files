//! Row selection: a name-keyed set (survives refresh/resort — a rename or
//! re-list keeps the same *entries* highlighted even though their
//! positions shift) plus cursor/anchor indices into `visible` for keyboard
//! navigation and Shift-range selection.
//!
//! [`Selection`] never touches `entries`/`visible` itself — the owner
//! (`DirectoryView`) resolves indices to names before calling in, and
//! resolves names back to rows when rendering. That keeps this module
//! testable with plain names, no `FileEntry`/backend involved.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

#[derive(Debug, Clone, Default)]
pub struct Selection {
    selected: HashSet<OsString>,
    /// Index into `visible` the keyboard cursor sits on. `None` when the
    /// directory is empty or nothing has been clicked/moved to yet.
    cursor: Option<usize>,
    /// Index into `visible` a Shift+click/Shift+arrow range extends from.
    /// Stays put across a range selection; a plain click/move or Ctrl+click
    /// resets it to the new position.
    anchor: Option<usize>,
    /// Bumped by every change to `selected`, so a cache built from the set
    /// (the status bar's size total, `summary.rs`) can tell it is stale
    /// without comparing the set itself.
    revision: u64,
    /// What [`Self::hold`] took out, until the person selects something
    /// else.
    held: Option<Held>,
    /// How many items have been held, to tell one hold from the next.
    holds: u64,
    /// The name on the row the view moved the cursor to, because the
    /// cursor's own item went. The person never pointed at it, so no key
    /// acts on it until they move.
    stray: Option<OsString>,
    /// The stray row is there in place of a held item. Unlike `held` this
    /// lasts until the person moves, also when they let the item go.
    stray_for_held: bool,
}

/// An item that has lost its name for a moment: a rename of it is running,
/// and the rows no longer say which file has the old name. While it is held
/// nothing can act on that name.
#[derive(Debug, Clone)]
pub struct Held {
    name: OsString,
    /// The name the running rename gives it.
    new_name: OsString,
    selected: bool,
    /// The person has Ctrl+clicked the new name, so what they left there is
    /// not to be changed.
    chosen_by_hand: bool,
    /// Whether the cursor and the anchor were on it.
    pub cursor: bool,
    pub anchor: bool,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Changes whenever the selected set changes; see the field.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    pub fn is_selected(&self, name: &OsStr) -> bool {
        self.selected.contains(name)
    }

    pub fn selected_names(&self) -> impl Iterator<Item = &OsString> {
        self.selected.iter()
    }

    pub fn len(&self) -> usize {
        self.selected.len()
    }

    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    /// Takes `name` out of the selection until it is known which file it
    /// was. `new_name` is what the running rename calls it. `cursor` and
    /// `anchor` say whether those were on it.
    pub fn hold(&mut self, name: &OsStr, new_name: &OsStr, cursor: bool, anchor: bool) {
        let selected = self.is_selected(name);
        self.forget(name);
        if anchor {
            self.anchor = None;
        }
        // The row the cursor stays on may be another file's now.
        if cursor {
            self.stray = Some(name.to_owned());
            self.stray_for_held = true;
        }
        if selected || cursor || anchor {
            self.holds = self.holds.wrapping_add(1);
            self.held = Some(Held {
                name: name.to_owned(),
                new_name: new_name.to_owned(),
                selected,
                chosen_by_hand: false,
                cursor,
                anchor,
            });
        }
    }

    /// Whether an item is held.
    pub fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    /// Which hold has left nothing selected, `None` when none has.
    pub fn waiting_for(&self) -> Option<u64> {
        let held = self.held.as_ref()?;
        (held.selected && self.selected.is_empty()).then_some(self.holds)
    }

    /// The view has moved the cursor to the row of `name` on its own.
    pub fn stray_to(&mut self, name: OsString) {
        self.stray = Some(name);
    }

    /// Whether the cursor was put on `name` by the view, not the person.
    pub fn is_stray(&self, name: &OsStr) -> bool {
        self.stray.as_deref() == Some(name)
    }

    /// Whether the cursor is on `name` only because a held item had to be
    /// left: not a row to pick for the person.
    pub fn stands_in_for_held(&self, name: &OsStr) -> bool {
        self.stray_for_held && self.is_stray(name)
    }

    /// The person has put the cursor on row `index`.
    pub fn place_cursor(&mut self, index: usize) {
        self.forget_stray();
        self.cursor = Some(index);
    }

    /// The view is in another folder: nothing here was lost.
    pub fn forget_stray(&mut self) {
        self.stray = None;
        self.stray_for_held = false;
    }

    /// What was held for `name`; `None` once the person has selected
    /// something else.
    pub fn release(&mut self, name: &OsStr) -> Option<Held> {
        self.held.take_if(|held| held.name == name)
    }

    /// Selects a held item again, now called `name`. The owner moves the
    /// cursor and the anchor, because it knows the rows.
    pub fn put_back(&mut self, held: &Held, name: OsString) {
        // The cursor is going back to its own item.
        if held.cursor && self.is_stray(&name) {
            self.forget_stray();
        }
        if held.selected && !(held.chosen_by_hand && name == held.new_name) {
            self.touch();
            self.selected.insert(name);
        }
    }

    /// Moves the anchor alone, for when rows shift under it.
    pub fn set_anchor(&mut self, anchor: Option<usize>) {
        self.anchor = anchor;
    }

    /// Clears the selection but leaves the cursor where it is — used when
    /// hidden files toggle or a resort changes `visible` under an
    /// unrelated cursor move, never for a fresh navigation (see
    /// `DirectoryView::navigate`, which resets the whole `Selection`).
    pub fn clear(&mut self) {
        self.touch();
        self.held = None;
        self.selected.clear();
        self.anchor = None;
    }

    /// A plain click (or plain cursor move) landing on `visible[index]`:
    /// select only that row, move the cursor and anchor there.
    pub fn click(&mut self, index: usize, name: OsString) {
        self.touch();
        self.held = None;
        self.selected.clear();
        self.selected.insert(name);
        self.place_cursor(index);
        self.anchor = Some(index);
    }

    /// Ctrl+click: toggle membership without touching the rest of the
    /// selection; the cursor and anchor both follow to the clicked row
    /// (matching most file managers: the next Shift+click ranges from the
    /// most recent Ctrl+click, not some earlier plain click).
    ///
    /// A held item stays held, to join this selection when it has a name
    /// again, unless the click is on the name it was held under: then the
    /// person has said what they want of that name.
    /// Clicks on the name the running rename gives it keep the hold, so that
    /// a failed rename still finds the item, but what they leave under that
    /// name stands.
    pub fn toggle_click(&mut self, index: usize, name: OsString) {
        self.touch();
        self.held.take_if(|held| held.name == name);
        if let Some(held) = self.held.as_mut() {
            // The cursor and the anchor have left it.
            held.cursor = false;
            held.anchor = false;
            held.chosen_by_hand |= held.new_name == name;
        }
        if !self.selected.remove(&name) {
            self.selected.insert(name);
        }
        self.place_cursor(index);
        self.anchor = Some(index);
    }

    /// Shift+click/Shift+arrow: select exactly `names` (the caller
    /// resolves the anchor..=index range in `visible` to names before
    /// calling), move the cursor to `index`, and leave the anchor as it
    /// was — a second Shift+click re-ranges from the same anchor rather
    /// than the last endpoint.
    pub fn range_select(&mut self, index: usize, names: impl IntoIterator<Item = OsString>) {
        self.touch();
        self.held = None;
        self.selected.clear();
        self.selected.extend(names);
        self.place_cursor(index);
        if self.anchor.is_none() {
            self.anchor = Some(index);
        }
    }

    pub fn select_all(&mut self, names: impl IntoIterator<Item = OsString>) {
        self.touch();
        self.held = None;
        self.selected.clear();
        self.selected.extend(names);
    }

    /// Move the cursor without changing the selection set or anchor —
    /// used only to clamp the cursor after a resort/refresh drops it out
    /// of range; ordinary cursor movement goes through [`Self::click`].
    pub fn set_cursor(&mut self, cursor: Option<usize>) {
        self.cursor = cursor;
    }

    /// Drops every selected name that `keep` rejects.
    pub fn retain(&mut self, keep: impl Fn(&OsStr) -> bool) {
        let before = self.selected.len();
        self.selected.retain(|name| keep(name));
        if self.selected.len() != before {
            self.touch();
        }
    }

    /// Drops `name` from the selection if it's there — a no-op otherwise.
    /// Used when a watched removal (or the "from" half of a watched
    /// rename) takes an entry out from under the user (Stage 5:
    /// `DirectoryView::apply_watch_events`). Deliberately narrower than
    /// [`Self::clear`]: one entry disappearing shouldn't touch anything
    /// else that's still selected, or the anchor a Shift-range is tracking.
    pub fn forget(&mut self, name: &OsStr) {
        if self.selected.remove(name) {
            self.touch();
        }
    }

    /// Renames that happened together: what was selected under an old name
    /// is selected under the new one, also when two items swap names. A new
    /// name that was already selected was about another item.
    pub fn rename_all(&mut self, pairs: &[(OsString, OsString)]) {
        // Every name is taken out before any is added.
        let moved: Vec<OsString> = pairs
            .iter()
            .filter(|(from, _)| self.selected.contains(from))
            .map(|(_, to)| to.clone())
            .collect();
        for (from, to) in pairs {
            self.forget(from);
            self.forget(to);
        }
        if !moved.is_empty() {
            self.touch();
            self.selected.extend(moved);
        }
    }

    /// A watched rename: if `from` was selected, `to` becomes selected in
    /// its place. This is the whole point of keying `selected` by name
    /// instead of by row index — a rename firing mid-burst doesn't have to
    /// know or care where either name currently sits in `visible` for the
    /// selection to survive it.
    pub fn rename(&mut self, from: &OsStr, to: OsString) {
        if self.is_stray(from) {
            self.stray = Some(to.clone());
        }
        if self.selected.remove(from) {
            self.touch();
            self.selected.insert(to);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn click_replaces_selection_and_moves_cursor_and_anchor() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.click(2, name("c"));
        assert!(!selection.is_selected(&name("a")));
        assert!(selection.is_selected(&name("c")));
        assert_eq!(selection.cursor(), Some(2));
        assert_eq!(selection.anchor(), Some(2));
        assert_eq!(selection.len(), 1);
    }

    #[test]
    fn toggle_click_adds_and_removes_without_touching_rest() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.toggle_click(1, name("b"));
        assert!(selection.is_selected(&name("a")));
        assert!(selection.is_selected(&name("b")));
        assert_eq!(selection.len(), 2);

        selection.toggle_click(1, name("b"));
        assert!(!selection.is_selected(&name("b")));
        assert!(selection.is_selected(&name("a")));
        assert_eq!(selection.len(), 1);
    }

    #[test]
    fn range_select_keeps_the_original_anchor_across_re_ranges() {
        let mut selection = Selection::new();
        selection.click(1, name("b")); // anchor = 1
        selection.range_select(3, [name("b"), name("c"), name("d")]);
        assert_eq!(selection.anchor(), Some(1));
        assert_eq!(selection.cursor(), Some(3));
        assert_eq!(selection.len(), 3);

        // A second Shift+something re-ranges from the *same* anchor (1),
        // not from the cursor the first range left at 3.
        selection.range_select(0, [name("a"), name("b")]);
        assert_eq!(selection.anchor(), Some(1));
        assert_eq!(selection.cursor(), Some(0));
        assert_eq!(selection.len(), 2);
    }

    #[test]
    fn select_all_replaces_selection() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.select_all([name("a"), name("b"), name("c")]);
        assert_eq!(selection.len(), 3);
    }

    #[test]
    fn selected_names_iterates_the_current_set() {
        let mut selection = Selection::new();
        selection.select_all([name("a"), name("b")]);
        let mut names: Vec<_> = selection.selected_names().cloned().collect();
        names.sort();
        assert_eq!(names, vec![name("a"), name("b")]);
    }

    #[test]
    fn clear_empties_selection_and_anchor_but_not_cursor() {
        let mut selection = Selection::new();
        selection.click(2, name("c"));
        selection.clear();
        assert!(selection.is_empty());
        assert_eq!(selection.anchor(), None);
        assert_eq!(selection.cursor(), Some(2));
    }

    /// `a`, selected and under the cursor, then held.
    fn holding() -> Selection {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.hold(&name("a"), &name("x"), true, true);
        assert!(selection.waiting_for().is_some());
        selection
    }

    #[test]
    fn a_new_selection_lets_a_held_item_go() {
        let selects: [fn(&mut Selection); 4] = [
            Selection::clear,
            |selection| selection.click(1, name("b")),
            |selection| selection.range_select(1, [name("b")]),
            |selection| selection.select_all([name("b")]),
        ];
        for (at, select) in selects.into_iter().enumerate() {
            let mut selection = holding();
            select(&mut selection);
            assert!(selection.release(&name("a")).is_none(), "{at}");
        }
    }

    #[test]
    fn a_ctrl_click_elsewhere_keeps_a_held_item_and_takes_its_marks() {
        let mut selection = holding();
        selection.toggle_click(1, name("b"));
        let held = selection.release(&name("a")).expect("still held");
        assert!(!held.cursor && !held.anchor);
        selection.put_back(&held, name("x"));
        assert_eq!(selection.len(), 2);
    }

    #[test]
    fn a_ctrl_click_on_the_held_name_lets_it_go() {
        let mut selection = holding();
        selection.toggle_click(0, name("a"));
        assert!(selection.release(&name("a")).is_none());
    }

    #[test]
    fn a_cursor_the_view_moved_is_trusted_again_once_the_person_moves() {
        let mut selection = Selection::new();
        selection.stray_to(name("b"));
        selection.rename(&name("b"), name("c"));
        assert!(selection.is_stray(&name("c")), "the mark follows a rename");
        selection.place_cursor(1);
        assert!(!selection.is_stray(&name("c")));
    }

    #[test]
    fn set_cursor_does_not_touch_selection() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.set_cursor(Some(5));
        assert_eq!(selection.cursor(), Some(5));
        assert!(selection.is_selected(&name("a")));
    }

    // ── Stage 5: watch events ───────────────────────────────────────────

    #[test]
    fn forget_drops_only_the_named_entry() {
        let mut selection = Selection::new();
        selection.select_all([name("a"), name("b")]);
        selection.forget(&name("a"));
        assert!(!selection.is_selected(&name("a")));
        assert!(selection.is_selected(&name("b")));
        assert_eq!(selection.len(), 1);
    }

    #[test]
    fn forgetting_an_unselected_name_is_a_no_op() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.forget(&name("z"));
        assert!(selection.is_selected(&name("a")));
        assert_eq!(selection.len(), 1);
    }

    #[test]
    fn rename_moves_a_selected_name_to_its_new_name() {
        let mut selection = Selection::new();
        selection.select_all([name("a"), name("b")]);
        selection.rename(&name("a"), name("a-renamed"));
        assert!(!selection.is_selected(&name("a")));
        assert!(selection.is_selected(&name("a-renamed")));
        assert!(selection.is_selected(&name("b")));
        assert_eq!(selection.len(), 2);
    }

    #[test]
    fn renaming_an_unselected_name_does_not_select_the_new_name() {
        let mut selection = Selection::new();
        selection.click(0, name("a"));
        selection.rename(&name("untouched"), name("still-untouched"));
        assert!(!selection.is_selected(&name("still-untouched")));
        assert_eq!(selection.len(), 1);
    }
}
