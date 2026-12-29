//! Breadcrumb pills for the active [`DirectoryView`]'s location, and the
//! Ctrl+L "edit as text" mode that swaps them for an editable path/URI
//! [`text_input`].
//!
//! Lives outside `ui::dirview`'s module tree (unlike `dirview::list`/
//! `dirview::grid`, which sit inside it and can reach `DirectoryView`'s
//! private fields): this only ever reads `DirectoryView`'s public surface
//! (`location()`/`path_edit()`) and constructs its `Message` values, the
//! same boundary `ui::explorer`/`ui::header` already respect.

use std::path::{Component, PathBuf};

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self as advanced_widget, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::widget::{container, responsive, row, text_input};
use iced::{Center, Element, Event, Fill, Length, Point, Rectangle, Shrink, Size, mouse};
use midgard::icon::Icon;
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style, widget};

use crate::action::Action;
use crate::core::vfs::Location;
use crate::tr_static;
use crate::ui::dirview::{self, DirectoryView};
use crate::ui::display_name;
use crate::ui::fitted_line::natural_width;
use crate::ui::held_field::HeldField;

/// Widget id for the path/URI editor. `ui::dirview`'s `Action::EditPath`
/// handler focuses and select-alls this exact id when Ctrl+L (or the
/// header's edit-pencil button) fires — the id has to be shared between
/// "who builds the widget" (here) and "who issues the focus/select_all
/// operations" (`DirectoryView::apply_action`), so it's `pub` rather than
/// private to this module.
pub const PATH_INPUT_ID: &str = "skidbladnir-breadcrumb-path-input";

/// Renders either the breadcrumb pill trail or (while `state.path_edit()`
/// is `Some`) the editable field it swaps for.
pub fn view<'a>(t: &'a Theme, state: &'a DirectoryView) -> Element<'a, dirview::Message> {
    match state.path_edit() {
        Some(buffer) => editor(t, buffer, state.field_keeps_focus()),
        None => pills(t, state.location()),
    }
}

fn editor<'a>(t: &'a Theme, buffer: &'a str, keeps: bool) -> Element<'a, dirview::Message> {
    let field = text_input(tr_static!("breadcrumb-path-placeholder"), buffer)
        .id(PATH_INPUT_ID)
        .on_input(dirview::Message::PathInputChanged)
        .on_submit(dirview::Message::PathSubmitted)
        .style(style::text_input::rest(t, Chrome::Window))
        .font(convert::mono_font(t))
        .size(t.typography.roles.secondary.size)
        .width(Fill);
    HeldField::new(field, buffer, keeps).into()
}

/// `name`, shortened in the middle if it is wider than `room`.
fn fitted(t: &Theme, name: &str, room: f32) -> String {
    let size = t.typography.roles.secondary.size;
    let font = convert::ui_font(t);
    display_name::shorten_until(name, |text| natural_width(text, size, font) <= room)
        // Not even the shortest form fits.
        .unwrap_or_else(|| "…".to_owned())
}

/// The trail is `widget::breadcrumb` since saola-theme 0.8.0: its labels
/// are now `impl IntoFragment` (owned `String`s welcome), which was the
/// one bound keeping this module on a hand-rolled copy of the recipe —
/// crumb labels here are computed fresh every `view()` from `Location`
/// components (`to_string_lossy`/`format!` all produce owned `String`s).
/// The constructor's contract for the current crumb is `on_press: None`
/// ("the crumb already standing in should do nothing"), so the last crumb
/// is no longer clickable — previously it re-navigated to itself.
fn pills<'a>(t: &'a Theme, location: &'a Location) -> Element<'a, dirview::Message> {
    let mut crumbs: Vec<(String, Option<dirview::Message>)> = Vec::new();

    let root = Location {
        scheme: location.scheme.clone(),
        authority: location.authority.clone(),
        path: PathBuf::from("/"),
    };

    // A remote location gets a leading identity pill ("sftp://host") ahead
    // of the ordinary path trail — the style guide's "renders an authority
    // pill for remote locations" requirement. It jumps to that authority's
    // root, same as the plain "/" pill below.
    if let Some(authority) = &location.authority {
        crumbs.push((
            display_name::readable_words(&format!("{}://{authority}", location.scheme)),
            Some(dirview::Message::BreadcrumbClicked(root.clone())),
        ));
    }

    let components: Vec<_> = location
        .path
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();

    let is_root = components.is_empty();
    crumbs.push((
        "/".to_owned(),
        (!is_root).then_some(dirview::Message::BreadcrumbClicked(root)),
    ));

    let mut cumulative = PathBuf::from("/");
    let last_index = components.len().saturating_sub(1);
    for (index, part) in components.iter().enumerate() {
        cumulative.push(part);
        let target = Location {
            scheme: location.scheme.clone(),
            authority: location.authority.clone(),
            path: cumulative.clone(),
        };
        // Only the label is made readable: the path identity stays in
        // `target.path` as a real `PathBuf`.
        crumbs.push((
            display_name::readable(part),
            (index != last_index).then_some(dirview::Message::BreadcrumbClicked(target)),
        ));
    }

    // `widget::breadcrumb` scrolls inside its width, anchored to the current
    // (last) crumb, so it is the front of a deep path that goes out of view.
    // A current folder's name wider than all of that would lose its start
    // with no sign, so it is shortened to the width, which `responsive`
    // tells us.
    let trail = responsive(move |size| {
        let mut crumbs = crumbs.clone();
        if let Some((name, _)) = crumbs.last_mut() {
            *name = fitted(t, name, size.width - 2.0 * PADDINGS.breadcrumb[1]);
        }
        Element::new(RailBelow(widget::breadcrumb(
            t,
            Chrome::Window,
            crumbs,
            Fill,
        )))
    })
    .height(Shrink);

    // The edit-pencil gives a mouse-only path into `Action::EditPath` —
    // Ctrl+L is the primary trigger, this is parity for anyone not
    // driving the keyboard.
    let edit = widget::icon_button(
        t,
        Chrome::Window,
        Icon::Pencil,
        None,
        t.ground(Chrome::Window).text.primary.into_iced(),
        Some(dirview::Message::Action(Action::EditPath)),
    );

    row![container(trail).width(Fill), edit]
        .align_y(Center)
        .width(Fill)
        .into()
}

/// Keeps the trail's scroll bar under the crumbs.
///
/// `widget::breadcrumb` draws its bar over the foot of its own box, which is
/// as high as the crumbs, so the bar lay over them. This makes that box reach
/// from the top of the crumbs, centred in the line as they were, down to the
/// foot of the line: the bar is drawn there, in room the line has anyway.
///
/// It only changes the limits and the position; the widget state is the
/// trail's own.
struct RailBelow<'a, Message>(Element<'a, Message>);

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for RailBelow<'_, Message> {
    fn tag(&self) -> advanced_widget::tree::Tag {
        self.0.as_widget().tag()
    }

    fn state(&self) -> advanced_widget::tree::State {
        self.0.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.0.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.0.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.0.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let trail = self.0.as_widget_mut();
        // First as high as it likes, to learn how high the crumbs are.
        let natural = trail.layout(tree, renderer, limits);
        // The toolbar gives the path one line as its most.
        let line = limits.max().height;
        let top = if line.is_finite() {
            ((line - natural.size().height) / 2.0).max(0.0)
        } else {
            0.0
        };
        if top == 0.0 {
            return layout::Node::with_children(natural.size(), vec![natural]);
        }
        let reach = line - top;
        let trail = trail
            .layout(
                tree,
                renderer,
                &layout::Limits::new(
                    Size::new(limits.min().width, reach),
                    Size::new(limits.max().width, reach),
                ),
            )
            .move_to(Point::new(0.0, top));
        layout::Node::with_children(Size::new(trail.size().width, line), vec![trail])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn advanced_widget::Operation,
    ) {
        if let Some(layout) = layout.children().next() {
            self.0
                .as_widget_mut()
                .operate(tree, layout, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some(layout) = layout.children().next() {
            self.0.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        layout
            .children()
            .next()
            .map_or_else(Default::default, |layout| {
                self.0
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(layout) = layout.children().next() {
            self.0
                .as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
    }
}

// `pills`/`editor` build `Element`s directly and have no pure logic of
// their own to unit test in isolation (no iced test harness renders a
// tree here) — the behavior they wire up (breadcrumb click ->
// `Event::OpenDirectory`, path submit -> parse -> navigate, the Ctrl+L
// round trip) is exercised in `ui::dirview::mod`'s tests instead, where
// `DirectoryView::update`/`apply_action` are directly reachable without
// constructing a real render tree.
