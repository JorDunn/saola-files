//! Context menu (the header's overflow button) and Open-with popover.
//!
//! Both render as a popover stacked over the directory view's content
//! via `ui::layers`, with a full-bleed scrim `mouse_area` behind
//! it that closes the menu on any outside click — the style guide's §6
//! Popover rule ("only one popover open at a time… anchored… must never
//! overlap the control that opened them") adapted from the panel's
//! layer-shell popovers to this ordinary window's overlay stack (this app
//! has no layer-shell surfaces at all — see this crate's top-level docs).
//! An iced button without `.on_press` renders `Disabled` **and does not
//! capture its press** (CLAUDE.md gotcha) — the scrim is a bare
//! `mouse_area`, not a button, specifically so a click on it always
//! registers and closes the menu rather than silently doing nothing.
//!
//! Lives outside `ui::dirview`'s module tree, like `ui::breadcrumbs`/
//! `ui::header`: it only ever reads `DirectoryView`'s public surface and
//! constructs `dirview::Message` values, the same boundary those two
//! files already respect.
//!
//! **Scope, updated Stage 8:** Cut/Copy/Paste/Rename/New Folder/New File
//! joined Open/Open with…/Open in terminal/custom actions this stage, now
//! that `core::fs::ops` and `dirview::rename` exist to actually back them.
//! Paste is worded/gated on whether the clipboard has anything
//! (`clipboard_has_contents`, threaded in at render time the same way
//! `mime_db`/`apps_db` already are — CLAUDE.md's capability-honest
//! posture: an always-enabled Paste that silently does nothing would be a
//! fake affordance).
//!
//! **Scope, updated Stage 9:** Delete joined the menu, worded per
//! `Caps::TRASH` ("Move to Trash" when the backend can, "Delete" — and
//! nothing else, no extra parenthetical — when it can't, since the row
//! itself is the only place that wording needs to live). There is
//! deliberately no second "Delete Permanently" row here: Shift+Delete
//! covers that already, and a menu offering *two* delete rows next to each
//! other reads as more dangerous, not more honest — the capability-honest
//! posture is about not hiding what a control does, not about surfacing
//! every possible variant of it in the menu.
//!
//! **Scope, updated Stage 13:** "Properties" joined the menu, the mouse
//! path to the same dialog Alt+Enter opens (`ui::dialogs::properties`).
//! Shown whenever the selection isn't empty, same gate `Copy`/`Cut` already
//! use.
//!
//! **The context menu is a table.** [`CONTEXT_MENU`] lists every fixed
//! row once, in display order, each with a predicate deciding whether it
//! shows for the current [`MenuContext`]. Adding an entry is adding one
//! line there (plus its `dirview::menu::Message` variant and handler).
//! The config-defined `[[action]]` rows follow the table: there can be any
//! number of them, so they are appended by `context_menu` itself.
//!
//! **Anchoring.** Opened from a right-click or the Menu key, the popovers
//! hang from the pointer or the cursor row (`DirectoryView::
//! menu_anchor_rect`) and are placed by `ui::anchored`, which flips them at
//! the window edge once the menu's real size is known (the rule itself is
//! `ui::menu_placement`). Opened from the header's overflow button they are
//! drawn over the whole explorer (`header_layer`), at the top right, under
//! that button: it stays at the right end of the toolbar's first line.

use std::ffi::OsStr;

use iced::widget::{
    Space, Stack, button, column, container, mouse_area, responsive, row, scrollable, text,
};
use iced::{Element, Fill, Rectangle, Shrink};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::widget::{self as saola_widget, Emphasis};
use midgard::{Chrome, ColorExt, Theme, convert, style};

use crate::action::Action;
use crate::core::apps::{AppsDb, DesktopEntry};
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::mime::{MimeDb, needs_sniff};
use crate::core::vfs::{Caps, Location};
use crate::options::MenuAction;
use crate::{msg, tr_static};

use super::anchored::Anchored;
use super::dirview::{DirectoryView, Message, menu};
use super::display_name;
use super::{header, layers};

/// Stacks a popover opened by a right-click or the Menu key, if one is open,
/// over `content` (the ordinary directory view). With none it is still a
/// stack, of `content` alone, so that the widget tree keeps its shape
/// (`ui::layers`). Called from `DirectoryView::view` once per frame.
pub fn overlay<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    apps_db: &'a AppsDb,
    clipboard_has_contents: bool,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    let layers = state.menu_anchor_rect(&t.sizes).and_then(|anchor| {
        let popover = open_popover(t, state, mime_db, apps_db, clipboard_has_contents)?;
        // The list of "Open with" is placed for itself, not where the menu was.
        // Its note that no application is known keeps no place: it has no row
        // to move, and a list that takes its place needs room of its own.
        let list = state.open_with_open();
        let keep = (!list || state.menu_lists_apps()).then_some(list);
        Some(popover_layers(t, popover, Some((anchor, keep))))
    });
    layers::over(content, layers.into_iter().flatten())
}

/// The layer of a popover opened from the header's overflow button, which
/// hangs under that button; none while there is none. It goes over the whole
/// explorer: the menu needs more width than a narrow listing has, and more
/// height than a short one.
pub fn header_layer<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    apps_db: &'a AppsDb,
    clipboard_has_contents: bool,
) -> Option<Element<'a, Message>> {
    let open = state.menu_open() || state.open_with_open();
    if !open || state.menu_anchor_rect(&t.sizes).is_some() {
        return None;
    }
    // `responsive` tells us the explorer's width, and so the toolbar's: what
    // that has no room for is in the context menu.
    let layer = responsive(move |size| {
        let toolbar = size.width - t.sizes.window_sidebar - 3.0 * t.sizes.island_gap;
        let popover = if state.open_with_open() {
            open_with_popover(t, state, mime_db, apps_db)
        } else {
            let left_out = header::left_out(t, state, toolbar);
            context_menu(t, state, mime_db, clipboard_has_contents, &left_out)
        };
        Stack::with_children(popover_layers(t, popover, None)).into()
    });
    Some(layer.into())
}

/// The context menu or the Open-with list, whichever is open.
fn open_popover<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    apps_db: &'a AppsDb,
    clipboard_has_contents: bool,
) -> Option<Element<'a, Message>> {
    if state.open_with_open() {
        Some(open_with_popover(t, state, mime_db, apps_db))
    } else if state.menu_open() {
        Some(context_menu(t, state, mime_db, clipboard_has_contents, &[]))
    } else {
        None
    }
}

/// The scrim and the placed popover.
fn popover_layers<'a>(
    t: &'a Theme,
    popover: Element<'a, Message>,
    anchor: Option<(Rectangle, Option<bool>)>,
) -> [Element<'a, Message>; 2] {
    // The scrim closes on a right press as well: a right-click outside the
    // menu dismisses it rather than falling through to the list behind.
    let scrim = mouse_area(Space::new().width(Fill).height(Fill))
        .on_press(Message::Menu(menu::Message::Close))
        .on_right_press(Message::Menu(menu::Message::Close));
    // A bare `container` does not capture clicks, so a press on the menu's
    // own padding would fall through to the scrim and close it. Wrap it so
    // both buttons are swallowed (button-without-`on_press` gotcha, AGENTS.md).
    let swallow = Message::Menu(menu::Message::Swallow);
    let popover = mouse_area(popover)
        .on_press(swallow.clone())
        .on_right_press(swallow);
    let placed: Element<'a, Message> = match anchor {
        // Beside the click/row; flips at the edges (`ui::anchored`).
        Some((rect, keep)) => {
            let popover = Anchored::new(popover, rect, t.sizes.gap_tight);
            match keep {
                Some(list) => popover.keep_place(list).into(),
                None => popover.into(),
            }
        }
        None => container(popover)
            .width(Fill)
            .height(Fill)
            .padding(iced::Padding {
                // Under the toolbar's first line, inside the explorer's edges.
                top: t.sizes.island_gap + t.sizes.window_header,
                right: t.sizes.island_gap + t.sizes.pill_gap,
                bottom: 0.0,
                left: 0.0,
            })
            .align_x(iced::alignment::Horizontal::Right)
            .into(),
    };
    [scrim.into(), placed]
}

/// What a context-menu row's predicate gets to look at: the facts about
/// the current selection and app state that decide which rows show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MenuContext {
    /// How many entries are selected.
    pub(super) selected: usize,
    /// Whether the app's clipboard has anything to paste.
    pub(super) clipboard_has_contents: bool,
    /// Whether the current location's backend can trash (`Caps::TRASH`).
    /// Only resolved when something is selected, since only the delete
    /// rows read it.
    pub(super) can_trash: bool,
}

/// One fixed row of the context menu.
pub(super) struct MenuEntry {
    pub(super) glyph: Icon,
    /// Catalogue id of the label (wrapped in `msg!`); resolved with
    /// `i18n::lookup_static` when the row is drawn.
    pub(super) label_id: &'static str,
    /// Whether this row shows for a given context. A plain function
    /// pointer (`fn`), not a closure, so the whole table can be a `const`.
    pub(super) shown: fn(&MenuContext) -> bool,
    pub(super) message: menu::Message,
}

fn always(_: &MenuContext) -> bool {
    true
}

fn has_selection(ctx: &MenuContext) -> bool {
    ctx.selected > 0
}

fn no_selection(ctx: &MenuContext) -> bool {
    ctx.selected == 0
}

fn single_selection(ctx: &MenuContext) -> bool {
    ctx.selected == 1
}

fn several_selected(ctx: &MenuContext) -> bool {
    ctx.selected > 1
}

fn has_clipboard(ctx: &MenuContext) -> bool {
    ctx.clipboard_has_contents
}

fn has_selection_and_trash(ctx: &MenuContext) -> bool {
    has_selection(ctx) && ctx.can_trash
}

fn has_selection_without_trash(ctx: &MenuContext) -> bool {
    has_selection(ctx) && !ctx.can_trash
}

/// The context menu's fixed rows, in display order. "Move to Trash" and
/// "Delete" are the same action worded per `Caps::TRASH`; their predicates
/// are mutually exclusive, so exactly one of them shows with a selection.
#[rustfmt::skip]
pub(super) const CONTEXT_MENU: &[MenuEntry] = &[
    MenuEntry { glyph: Icon::ExternalLink,   label_id: msg!("menu-open"),             shown: has_selection,               message: menu::Message::OpenSelected },
    MenuEntry { glyph: Icon::Ellipsis,       label_id: msg!("menu-open-with"),        shown: has_selection,               message: menu::Message::OpenWithRequested },
    MenuEntry { glyph: Icon::Terminal,       label_id: msg!("menu-open-in-terminal"), shown: always,                      message: menu::Message::OpenTerminalRequested },
    MenuEntry { glyph: Icon::Copy,           label_id: msg!("menu-copy"),             shown: has_selection,               message: menu::Message::CopyRequested },
    MenuEntry { glyph: Icon::Scissors,       label_id: msg!("menu-cut"),              shown: has_selection,               message: menu::Message::CutRequested },
    MenuEntry { glyph: Icon::ClipboardPaste, label_id: msg!("menu-paste"),            shown: has_clipboard,               message: menu::Message::PasteRequested },
    MenuEntry { glyph: Icon::Pencil,         label_id: msg!("menu-rename"),           shown: single_selection,            message: menu::Message::RenameRequested },
    MenuEntry { glyph: Icon::Pencil,         label_id: msg!("menu-rename-many"),      shown: several_selected,            message: menu::Message::BulkRenameRequested },
    MenuEntry { glyph: Icon::Trash2,         label_id: msg!("menu-move-to-trash"),    shown: has_selection_and_trash,     message: menu::Message::DeleteRequested },
    MenuEntry { glyph: Icon::Trash2,         label_id: msg!("menu-delete"),           shown: has_selection_without_trash, message: menu::Message::DeleteRequested },
    MenuEntry { glyph: Icon::FolderPlus,     label_id: msg!("menu-new-folder"),       shown: always,                      message: menu::Message::NewFolderRequested },
    MenuEntry { glyph: Icon::FilePlus,       label_id: msg!("menu-new-file"),         shown: always,                      message: menu::Message::NewFileRequested },
    MenuEntry { glyph: Icon::Info,           label_id: msg!("menu-properties"),       shown: has_selection,               message: menu::Message::PropertiesRequested },
    MenuEntry { glyph: Icon::Info,           label_id: msg!("menu-folder-properties"), shown: no_selection,                message: menu::Message::FolderPropertiesRequested },
    // --- features: insert one row at the position it should display ---
];

/// The table rows that show for `ctx`, in display order.
pub(super) fn visible_entries(ctx: &MenuContext) -> impl Iterator<Item = &'static MenuEntry> + '_ {
    CONTEXT_MENU.iter().filter(move |entry| (entry.shown)(ctx))
}

fn context_menu<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    clipboard_has_contents: bool,
    left_out: &[Action],
) -> Element<'a, Message> {
    let selected = state.menu_item_count();
    let ctx = MenuContext {
        selected,
        clipboard_has_contents,
        // `caps()` resolves a backend, so only ask when a row needs it.
        can_trash: selected > 0 && state.caps().contains(Caps::TRASH),
    };

    // The toolbar's buttons come first, as they are above the rest.
    let mut items: Vec<Element<'a, Message>> = left_out
        .iter()
        .map(|action| toolbar_row(t, state, *action))
        .collect();
    items.extend(visible_entries(&ctx).map(|entry| {
        menu_row(
            t,
            entry.glyph,
            crate::i18n::lookup_static(entry.label_id),
            Message::Menu(entry.message.clone()),
        )
    }));

    if selected > 0 && !state.actions().is_empty() {
        let scheme = &state.location().scheme;
        let rows = state.menu_actions(
            mime_db.revision(),
            |entry| type_can_change(entry, mime_db),
            |entries| {
                let mimetypes: Vec<String> = entries
                    .iter()
                    .map(|entry| entry_mimetype(state.location(), entry, mime_db))
                    .collect();
                let applies = |action: &MenuAction| {
                    mimetypes
                        .iter()
                        .all(|mime| action_applies(action, mime, scheme))
                };
                let actions = state.actions().iter().enumerate();
                actions
                    .filter(|(_, action)| applies(action))
                    .map(|(index, _)| index)
                    .collect()
            },
        );
        for (index, applies) in rows {
            if let Some(action) = state.actions().get(index) {
                let press = Message::Menu(menu::Message::CustomActionRequested(index));
                items.push(if applies {
                    menu_row(t, Icon::ChevronRight, &action.name, press)
                } else {
                    saola_widget::menu_row(
                        t,
                        Chrome::Window,
                        Some(Icon::ChevronRight),
                        &action.name,
                        disabled_tint(t),
                        None,
                    )
                });
            }
        }
    }

    // Scrolls only in a window too short for all of it.
    let rows = scrollable(column(items).width(t.sizes.menu_width))
        .style(style::scrollable::rest(t, Chrome::Window))
        .width(Shrink);
    popover_container(t, rows)
}

/// A toolbar button that has no room there, as a menu row.
fn toolbar_row<'a>(t: &'a Theme, state: &'a DirectoryView, action: Action) -> Element<'a, Message> {
    let (glyph, label) = match action {
        Action::HistoryBack => (Icon::ArrowLeft, tr_static!("menu-back")),
        Action::HistoryForward => (Icon::ArrowRight, tr_static!("menu-forward")),
        Action::Ascend => (Icon::ArrowUp, tr_static!("menu-up")),
        Action::SetViewGrid => (Icon::LayoutGrid, tr_static!("menu-grid-view")),
        Action::SetViewList => (Icon::List, tr_static!("menu-list-view")),
        Action::ToggleHidden if state.show_hidden() => (Icon::Eye, tr_static!("menu-hide-hidden")),
        Action::ToggleHidden => (Icon::EyeOff, tr_static!("menu-show-hidden")),
        // Only the toolbar's actions get here; refresh is the last of them.
        _ => (Icon::RefreshCw, tr_static!("menu-refresh")),
    };
    let enabled = match action {
        Action::HistoryBack => state.can_go_back(),
        Action::HistoryForward => state.can_go_forward(),
        _ => true,
    };
    let emphasis = if enabled {
        Emphasis::Quiet
    } else {
        Emphasis::Disabled
    };
    saola_widget::menu_row(
        t,
        Chrome::Window,
        Some(glyph),
        label,
        saola_widget::role(t, Chrome::Window, emphasis),
        enabled.then_some(Message::Menu(menu::Message::ToolbarAction(action))),
    )
}

fn open_with_popover<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    apps_db: &'a AppsDb,
) -> Element<'a, Message> {
    let Some(first) = state.first_selected() else {
        return popover_container(t, empty_note(t, tr_static!("menu-nothing-selected")));
    };
    let mimetype = entry_mimetype(state.location(), first, mime_db);
    let candidates = apps_db.candidates_for(&mimetype);
    let default_id = apps_db.default_for(&mimetype).map(|entry| entry.id.clone());
    let now: Vec<&str> = candidates.iter().map(|entry| entry.id.as_str()).collect();
    let rows = state.menu_apps(&now);

    if rows.is_empty() {
        return popover_container(t, empty_note(t, tr_static!("menu-no-known-app")));
    }

    let items: Vec<Element<'a, Message>> = rows
        .iter()
        .filter_map(|id| apps_db.entry(id))
        .map(|entry| {
            let applies = now.contains(&entry.id.as_str());
            let is_default = default_id.as_deref() == Some(entry.id.as_str());
            open_with_row(t, entry, applies && is_default, applies)
        })
        .collect();

    // Scrolls only in a window too short for all of it.
    let rows = scrollable(column(items).width(t.sizes.menu_width))
        .style(style::scrollable::rest(t, Chrome::Window))
        .width(Shrink);
    popover_container(t, rows)
}

/// Whether `entry` can turn out to be another type under the same name.
fn type_can_change(entry: &FileEntry, mime_db: &MimeDb) -> bool {
    entry.kind != EntryKind::Directory && needs_sniff(&mime_db.guess(&entry.name, None))
}

fn disabled_tint(t: &Theme) -> iced::Color {
    saola_widget::role(t, Chrome::Window, Emphasis::Disabled)
}

fn entry_mimetype(dir: &Location, entry: &FileEntry, mime_db: &MimeDb) -> String {
    if entry.kind == EntryKind::Directory {
        "inode/directory".to_owned()
    } else {
        mime_db.guess_entry(dir, &entry.name, entry.modified)
    }
}

/// Stage 12: delegates to `midgard::widget::menu_row` — the exact
/// upstream promotion of this crate's own local derivation (`style::
/// button::menu_row` + this constructor were "promoted from saola-files
/// `menus.rs`, two near-identical clones", per that helper's own doc
/// comment). Kept as a thin local wrapper (rather than rewriting every call
/// site's argument order) so every `menu_row(t, Icon::X, "label", message)`
/// call below stays unchanged.
fn menu_row<'a>(
    t: &'a Theme,
    glyph: Icon,
    label: &'a str,
    message: Message,
) -> Element<'a, Message> {
    let tint = saola_widget::role(t, Chrome::Window, Emphasis::Quiet);
    saola_widget::menu_row(t, Chrome::Window, Some(glyph), label, tint, Some(message))
}

fn open_with_row<'a>(
    t: &'a Theme,
    entry: &'a DesktopEntry,
    is_default: bool,
    applies: bool,
) -> Element<'a, Message> {
    let (glyph, tint) = if !applies {
        (Icon::ExternalLink, disabled_tint(t))
    } else if is_default {
        (
            Icon::Check,
            t.ground(Chrome::Window).interaction.accent_text.into_iced(),
        )
    } else {
        (
            Icon::ExternalLink,
            saola_widget::role(t, Chrome::Window, Emphasis::Quiet),
        )
    };
    let press = applies.then(|| Message::Menu(menu::Message::OpenWithChosen(entry.id.clone())));
    let shown = display_name::readable(OsStr::new(&entry.name));
    if shown == entry.name {
        return saola_widget::menu_row(t, Chrome::Window, Some(glyph), &entry.name, tint, press);
    }
    marked_menu_row(t, glyph, shown, tint, press)
}

/// `midgard::widget::menu_row` for a label that is not the app's own string:
/// theirs only borrows its label.
// TODO(libmidgard): `widget::menu_row` still borrows its label in 2.7.1. Once
// it takes an owned one (`impl Into<Cow<'a, str>>`), remove this copy.
fn marked_menu_row<'a>(
    t: &'a Theme,
    glyph: Icon,
    label: String,
    tint: iced::Color,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let enabled = on_press.is_some();
    let content = row![
        icon::icon(t, glyph, t.sizes.icon_menu, tint),
        text(label)
            .font(convert::ui_font(t))
            .size(t.typography.roles.body.size),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(iced::Center);
    button(content)
        .style(style::button::menu_row(t, Chrome::Window, enabled))
        .width(Fill)
        .padding(PADDINGS.strip)
        .on_press_maybe(on_press)
        .into()
}

fn empty_note<'a>(t: &'a Theme, message: &'a str) -> Element<'a, Message> {
    container(
        text(message)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font_regular(t))
            .color(t.ground(Chrome::Window).text.tertiary.into_iced()),
    )
    .padding(t.sizes.popover_padding / 2.0)
    .into()
}

fn popover_container<'a>(
    t: &'a Theme,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    container(content)
        .style(style::container::popover(t, Chrome::Window))
        .padding(t.sizes.popover_padding / 2.0)
        .into()
}

/// Whether `action` applies to a selection with resolved `mimetype` at
/// `scheme` — empty `mimetypes`/`schemes` means "applies everywhere" (per
/// [`MenuAction`]'s own docs). Pure and total,
/// so it's unit-tested directly against `MenuAction` fixtures rather
/// than needing a real `DirectoryView`/`MimeDb`.
pub(super) fn action_applies(action: &MenuAction, mimetype: &str, scheme: &str) -> bool {
    let mime_ok = action.mimetypes.is_empty()
        || action
            .mimetypes
            .iter()
            .any(|pattern| mime_pattern_matches(pattern, mimetype));
    let scheme_ok = action.schemes.is_empty() || action.schemes.iter().any(|s| s == scheme);
    mime_ok && scheme_ok
}

/// Matches a mimetype pattern of the host's against a resolved mimetype.
/// Supports the `"text/*"`-style top-level wildcard [`MenuAction`]'s docs
/// show as an example; anything else is an exact match.
fn mime_pattern_matches(pattern: &str, mimetype: &str) -> bool {
    match pattern.strip_suffix("/*") {
        Some(top) => mimetype.split('/').next() == Some(top),
        None => pattern == mimetype,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(selected: usize, clipboard_has_contents: bool, can_trash: bool) -> Vec<&'static str> {
        let ctx = MenuContext {
            selected,
            clipboard_has_contents,
            can_trash,
        };
        visible_entries(&ctx)
            .map(|entry| crate::i18n::lookup_static(entry.label_id))
            .collect()
    }

    // The expected lists below are the rows the pre-table, imperative
    // `context_menu` pushed for each case, in its order.

    #[test]
    fn menu_with_nothing_selected_and_an_empty_clipboard() {
        assert_eq!(
            labels(0, false, false),
            [
                "Open in terminal",
                "New Folder",
                "New File",
                "Folder properties"
            ]
        );
    }

    #[test]
    fn menu_with_nothing_selected_and_a_full_clipboard() {
        assert_eq!(
            labels(0, true, false),
            [
                "Open in terminal",
                "Paste",
                "New Folder",
                "New File",
                "Folder properties"
            ]
        );
    }

    #[test]
    fn menu_with_one_file_selected_on_a_trash_capable_backend() {
        assert_eq!(
            labels(1, false, true),
            [
                "Open",
                "Open with…",
                "Open in terminal",
                "Copy",
                "Cut",
                "Rename…",
                "Move to Trash",
                "New Folder",
                "New File",
                "Properties",
            ]
        );
    }

    #[test]
    fn menu_with_one_file_selected_without_trash_says_delete() {
        assert_eq!(
            labels(1, true, false),
            [
                "Open",
                "Open with…",
                "Open in terminal",
                "Copy",
                "Cut",
                "Paste",
                "Rename…",
                "Delete",
                "New Folder",
                "New File",
                "Properties",
            ]
        );
    }

    #[test]
    fn menu_with_several_selected_offers_bulk_rename_not_rename() {
        assert_eq!(
            labels(3, true, true),
            [
                "Open",
                "Open with…",
                "Open in terminal",
                "Copy",
                "Cut",
                "Paste",
                "Rename selected…",
                "Move to Trash",
                "New Folder",
                "New File",
                "Properties",
            ]
        );
    }

    #[test]
    fn every_row_sends_its_own_menu_message() {
        let ctx = MenuContext {
            selected: 1,
            clipboard_has_contents: true,
            can_trash: true,
        };
        let messages: Vec<String> = visible_entries(&ctx)
            .map(|entry| format!("{:?}", entry.message))
            .collect();
        assert_eq!(
            messages,
            [
                "OpenSelected",
                "OpenWithRequested",
                "OpenTerminalRequested",
                "CopyRequested",
                "CutRequested",
                "PasteRequested",
                "RenameRequested",
                "DeleteRequested",
                "NewFolderRequested",
                "NewFileRequested",
                "PropertiesRequested",
            ]
        );
    }

    fn action(mimetypes: &[&str], schemes: &[&str]) -> MenuAction {
        MenuAction {
            name: "Test action".to_owned(),
            token: "true".to_owned(),
            mimetypes: mimetypes.iter().map(|s| s.to_string()).collect(),
            schemes: schemes.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn empty_filters_apply_everywhere() {
        assert!(action_applies(&action(&[], &[]), "text/plain", "file"));
        assert!(action_applies(&action(&[], &[]), "image/png", "sftp"));
    }

    #[test]
    fn exact_mimetype_filter_matches_only_that_mimetype() {
        let a = action(&["text/plain"], &[]);
        assert!(action_applies(&a, "text/plain", "file"));
        assert!(!action_applies(&a, "text/markdown", "file"));
    }

    #[test]
    fn wildcard_mimetype_filter_matches_the_whole_top_level_type() {
        let a = action(&["text/*"], &[]);
        assert!(action_applies(&a, "text/plain", "file"));
        assert!(action_applies(&a, "text/markdown", "file"));
        assert!(!action_applies(&a, "image/png", "file"));
    }

    #[test]
    fn scheme_filter_excludes_other_schemes() {
        let a = action(&[], &["sftp"]);
        assert!(action_applies(&a, "text/plain", "sftp"));
        assert!(!action_applies(&a, "text/plain", "file"));
    }

    #[test]
    fn mimetype_and_scheme_filters_both_must_pass() {
        let a = action(&["text/*"], &["file"]);
        assert!(action_applies(&a, "text/plain", "file"));
        assert!(!action_applies(&a, "text/plain", "sftp"));
        assert!(!action_applies(&a, "image/png", "file"));
    }
}
