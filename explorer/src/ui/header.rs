//! The explorer toolbar: back/forward/up navigation, the breadcrumb (or
//! editable path) bar, the list/grid switcher, the hidden-files toggle, a
//! refresh button (only when the backend can't signal changes itself),
//! and an overflow menu slot.
//!
//! While it is one line it is `sizes.window_header` (46px) high — the same
//! token `ui::window`'s own title bar uses, so the two read at the same
//! rhythm. In a narrow window it takes a second line (`ui::toolbar_layout`).
//!
//! Every control here emits a [`crate::ui::dirview::Message`] directly —
//! there is no separate `header::Message`. Most controls send
//! `Message::Action(action::Action)`: a click on the Back button does
//! *exactly* what Alt+Left does, so both input paths funnel through the
//! same `Action` vocabulary and the same `DirectoryView::apply_action`
//! match arm (CLAUDE.md's messages rule — keyboard resolves through
//! `action::Action` — extended here to "mouse-driven equivalents of a
//! keyboard action reuse that same `Action`", not a second vocabulary).

use iced::widget::{button, container, row, text};
use iced::{Center, Element, Fill};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style, widget};

use crate::action::Action;
use crate::core::vfs::Caps;
use crate::options::View;
use crate::tr;
use crate::ui::breadcrumbs;
use crate::ui::dirview::{self, DirectoryView};
use crate::ui::fitted_line::natural_width;
use crate::ui::toolbar_layout::{self, Metrics, Parts, Toolbar};

/// The widths of the toolbar's children, in tree order (`toolbar_layout`),
/// worked out from the measures they are built with.
fn widths(t: &Theme, state: &DirectoryView) -> Vec<f32> {
    let s = &t.sizes;
    let button = s.icon_row + 2.0 * PADDINGS.icon_button[1];
    // Two segments of one glyph each, in their track.
    let switcher = 2.0 * (s.icon_row + 2.0 * s.island_gap) + s.segment_inset + 2.0 * s.track_inset;
    let label = natural_width(
        &tr!("header-hidden"),
        t.typography.roles.label.size,
        convert::ui_font(t),
    );
    let hidden = (s.icon_row + s.gap_tight + label).ceil() + 2.0 * PADDINGS.pill_button[1];
    // Back, forward, up, the path (laid out in what is left), and so on.
    let mut widths = vec![button, button, button, 0.0, switcher, hidden];
    if refreshes(state) {
        widths.push(button);
    }
    widths.push(button);
    widths
}

// Capability-honest UI (CLAUDE.md): a backend that can already signal
// changes (`Caps::WATCH`) doesn't get a manual refresh button — one would
// just be redundant chrome, not a real affordance.
fn refreshes(state: &DirectoryView) -> bool {
    !state.caps().contains(Caps::WATCH)
}

fn metrics(t: &Theme) -> Metrics {
    Metrics {
        gap: t.sizes.pill_gap,
        tight_gap: t.sizes.gap_tight,
        // Room for a folder's name of the usual length and the pencil.
        path_min: t.sizes.window_sidebar,
        line: t.sizes.hit_target_bar,
        height: t.sizes.window_header,
        path_indent: PADDINGS.icon_button[1],
    }
}

/// What a toolbar `width` wide has no room for: the menu of its button
/// offers these instead (`ui::menus`), in the order given.
pub(crate) fn left_out(t: &Theme, state: &DirectoryView, width: f32) -> Vec<Action> {
    let widths = widths(t, state);
    let arrangement = toolbar_layout::arrange(&widths, width, metrics(t));
    let other_view = match state.view_mode() {
        View::List => Action::SetViewGrid,
        View::Grid => Action::SetViewList,
    };
    // Child index, and what a click on it does.
    let mut buttons = vec![
        (0, Action::HistoryBack),
        (1, Action::HistoryForward),
        (2, Action::Ascend),
        (4, other_view),
        (5, Action::ToggleHidden),
    ];
    if refreshes(state) {
        buttons.push((6, Action::Refresh));
    }
    buttons
        .into_iter()
        .filter(|&(index, _)| !arrangement.shows(index))
        .map(|(_, action)| action)
        .collect()
}

pub fn view<'a>(t: &'a Theme, state: &'a DirectoryView) -> Element<'a, dirview::Message> {
    let nav = [
        nav_button(t, Icon::ArrowLeft, state.can_go_back(), Action::HistoryBack),
        nav_button(
            t,
            Icon::ArrowRight,
            state.can_go_forward(),
            Action::HistoryForward,
        ),
        // Ascend is always wired: at the filesystem root `location.parent()`
        // is `None`, so `apply_action` already degrades that to "no event"
        // rather than needing this button to know the root in advance.
        nav_button(t, Icon::ArrowUp, true, Action::Ascend),
    ];

    let mut controls = vec![
        view_switcher(t, state.view_mode()),
        hidden_toggle(t, state.show_hidden()),
    ];
    if refreshes(state) {
        controls.push(nav_button(t, Icon::RefreshCw, true, Action::Refresh));
    }

    // What gives way in a narrow window is in `toolbar_layout`.
    let content = Toolbar::new(
        Parts {
            nav,
            path: breadcrumbs::view(t, state),
            controls,
            menu: overflow_button(t),
        },
        widths(t, state),
        metrics(t),
    );

    // The toolbar is the second of the window's two chrome regions (the
    // places sidebar is the first) and takes the same recessed ground:
    // `style::container::inset` at `on(s).fill_subtle`, `radii.inset` —
    // Stage 12's upstreamed promotion of `container::tile`-at-`radii.inset`
    // (see `ui::sidebar::Sidebar::view`'s doc comment for the full
    // rationale). Sitting the navigation controls on a step of the window's
    // own foreground — rather than on the same ground the file listing uses
    // — is what stops the toolbar, the column headers and the rows below
    // them from reading as one undifferentiated sheet. Its inset from the
    // window edge and from the listing below comes from `ui::explorer`
    // (`sizes.island_gap`), not from here.
    container(content)
        .style(style::container::inset(t, Chrome::Window))
        .width(Fill)
        .into()
}

/// A bare-icon nav button. `enabled = false` deliberately omits
/// `.on_press` rather than attaching a no-op — the iced 0.14 gotcha
/// (CLAUDE.md): a button without `.on_press` renders `Disabled` and
/// doesn't capture its press, which is exactly "there's nowhere to go"
/// for Back/Forward at the ends of the history stacks. `style::button::
/// bare`'s own `Status::Disabled` arm dims *label text*, but an `Svg`
/// icon's tint is a fixed color baked in at build time — so this function
/// picks the dimmed `on(s).disabled` tint itself when `!enabled`,
/// exactly the tint `widget::icon_button`'s own doc comment says the caller
/// (not the button style) must choose.
fn nav_button<'a>(
    t: &'a Theme,
    glyph: Icon,
    enabled: bool,
    action: Action,
) -> Element<'a, dirview::Message> {
    let tint = if enabled {
        widget::role(t, Chrome::Window, widget::Emphasis::Rest)
    } else {
        widget::role(t, Chrome::Window, widget::Emphasis::Disabled)
    };
    widget::icon_button(
        t,
        Chrome::Window,
        glyph,
        None,
        tint,
        enabled.then_some(dirview::Message::Action(action)),
    )
}

/// The list/grid segmented switcher — `widget::segmented_row_icons` since
/// saola-theme 0.8.0, which restores the List/Grid glyphs Stage 12's
/// label-only `segmented_row` adoption had to drop (that constructor has
/// no icon slot; the icon-only sibling was added upstream for exactly
/// this view-switcher shape, per its doc comment).
fn view_switcher<'a>(t: &'a Theme, mode: View) -> Element<'a, dirview::Message> {
    widget::segmented_row_icons(
        t,
        Chrome::Window,
        &[(View::List, Icon::List), (View::Grid, Icon::LayoutGrid)],
        &mode,
        |target| {
            dirview::Message::Action(match target {
                View::List => Action::SetViewList,
                View::Grid => Action::SetViewGrid,
            })
        },
    )
}

/// The hidden-files toggle: an ordinary pill that's `active` (filled)
/// when dotfiles are showing, `rest` otherwise — the same on/off language
/// as the segmented switcher above, just a single control instead of two.
/// The glyph itself tracks the same state the label does: an open eye
/// once hidden files are showing, a slashed eye while they're hidden.
/// `style::button::emphasis` (Stage 12) picks between the two recipes
/// behind one closure type — the exact constraint that helper's own doc
/// comment names this call site as an example of.
fn hidden_toggle<'a>(t: &'a Theme, active: bool) -> Element<'a, dirview::Message> {
    let glyph = if active { Icon::Eye } else { Icon::EyeOff };
    // The glyph is tinted here, not by the button, so it takes the label
    // color of the filled or resting control it sits in.
    let ground = t.ground(Chrome::Window);
    let color = if active {
        ground.interaction.on_active
    } else {
        ground.control.rest_text
    };
    let content = row![
        icon::icon(t, glyph, t.sizes.icon_row, color.into_iced()),
        text(tr!("header-hidden"))
            .size(t.typography.roles.label.size)
            .font(convert::ui_font(t)),
    ]
    .spacing(t.sizes.gap_tight)
    .align_y(Center);
    button(content)
        .style(style::button::emphasis(t, Chrome::Window, active))
        .padding(PADDINGS.pill_button)
        .on_press(dirview::Message::Action(Action::ToggleHidden))
        .into()
}

/// The overflow menu trigger: opens `ui::menus`'s context menu
/// (`menu::Message::Open`) — Stage 6's real wiring of the chrome slot Stage 4
/// reserved.
fn overflow_button<'a>(t: &'a Theme) -> Element<'a, dirview::Message> {
    widget::icon_button(
        t,
        Chrome::Window,
        Icon::Ellipsis,
        None,
        t.ground(Chrome::Window).text.primary.into_iced(),
        Some(dirview::Message::Menu(dirview::menu::Message::Open)),
    )
}
