//! A single-child widget that places its child next to an anchor rectangle
//! using [`menu_placement::place`](super::menu_placement::place).
//!
//! Why a custom widget: where a popover goes depends on its own size
//! (does it fit below the pointer, or must it flip up?), and a plain
//! `view()` cannot know a widget's laid-out size. A widget's `layout` is
//! the one place in iced where both the available space (`limits`) and the
//! child's measured size (`child.layout(..)`) exist at the same time, so
//! the placement decision is made there.
//!
//! An open popover can grow (`dirview/menu_items.rs`). With
//! [`Anchored::keep_place`] it stays where it first went, so that nothing in
//! it moves under the pointer; what no longer fits below scrolls.
//!
//! The structure mirrors iced's own `pin` widget (iced_widget 0.14.2,
//! `pin.rs`): fill the parent, lay the child out with loose limits, move
//! the child's node. The only difference is *where* it moves it.
//!
//! Rust note: the `Widget` trait is iced's extension point; every method
//! below that is not `layout` just forwards to the child, using the child's
//! tree (the only child of this widget's own, which holds the place) and
//! layout node (always the only entry in `layout.children()`). The
//! forwarding uses `if let Some(..)` rather than `unwrap` because the
//! no-panic rule applies to widget code as much as anywhere else.

use iced::advanced::layout::{self, Layout};
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{self, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, mouse};

use super::menu_placement::place;

/// Where the popover went, and what that was worked out from. iced keeps it
/// in the widget tree from one frame to the next.
#[derive(Default)]
struct Placed(Option<(Rectangle, Size, bool, Point)>);

/// Places `content` beside `anchor` (see [`place`]); fills its parent so
/// that "the window" for the flip rule is the parent's bounds.
pub struct Anchored<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    anchor: Rectangle,
    gap: f32,
    key: Option<bool>,
}

impl<'a, Message, Theme, Renderer> Anchored<'a, Message, Theme, Renderer> {
    /// `anchor` is in the coordinate frame of this widget's own top-left;
    /// `gap` is the clearance kept between anchor and content.
    pub fn new(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
        anchor: Rectangle,
        gap: f32,
    ) -> Self {
        Self {
            content: content.into(),
            anchor,
            gap,
            key: None,
        }
    }

    /// The popover stays where it was first placed, however its content
    /// grows, until the anchor, the room or `key` changes. `key` tells one
    /// content from another that takes its place.
    pub fn keep_place(mut self, key: bool) -> Self {
        self.key = Some(key);
        self
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Anchored<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Placed>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Placed::default())
    }

    fn children(&self) -> Vec<widget::Tree> {
        vec![widget::Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut widget::Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let limits = limits.width(Length::Fill).height(Length::Fill);
        let bounds = limits.max();

        let Some(content) = tree.children.first_mut() else {
            return layout::Node::new(bounds);
        };
        // Where it went before, if it is still the same popover.
        let kept = self.key.and_then(|key| {
            let (anchor, room, last, origin) = tree.state.downcast_ref::<Placed>().0?;
            (anchor == self.anchor && room == bounds && last == key).then_some(origin)
        });
        // Measure the child with everything available, then decide where
        // it goes now that its size is known. A kept one has the room from
        // its place on.
        let room = kept.map_or(bounds, |at| {
            Size::new(bounds.width - at.x, bounds.height - at.y)
        });
        let node = self.content.as_widget_mut().layout(
            content,
            renderer,
            &layout::Limits::new(Size::ZERO, room),
        );
        let origin = kept.unwrap_or_else(|| place(self.anchor, node.size(), bounds, self.gap));
        if let Some(key) = self.key {
            tree.state.downcast_mut::<Placed>().0 = Some((self.anchor, bounds, key, origin));
        }
        let node = node.move_to(origin);

        let size = limits.resolve(Length::Fill, Length::Fill, Size::ZERO);
        layout::Node::with_children(size, vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        if let Some((tree, child)) = tree.children.first_mut().zip(layout.children().next()) {
            self.content
                .as_widget_mut()
                .operate(tree, child, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some((tree, child)) = tree.children.first_mut().zip(layout.children().next()) {
            self.content.as_widget_mut().update(
                tree, event, child, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        tree.children.first().zip(layout.children().next()).map_or(
            mouse::Interaction::None,
            |(tree, child)| {
                self.content
                    .as_widget()
                    .mouse_interaction(tree, child, cursor, viewport, renderer)
            },
        )
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some((tree, child)) = tree.children.first().zip(layout.children().next())
            && let Some(clipped) = layout.bounds().intersection(viewport)
        {
            self.content
                .as_widget()
                .draw(tree, renderer, theme, style, child, cursor, &clipped);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut widget::Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let (tree, child) = tree.children.first_mut().zip(layout.children().next())?;
        self.content
            .as_widget_mut()
            .overlay(tree, child, renderer, viewport, translation)
    }
}

impl<'a, Message, Theme, Renderer> From<Anchored<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(anchored: Anchored<'a, Message, Theme, Renderer>) -> Self {
        Element::new(anchored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::widget::Space;

    type Popover<'a> = Anchored<'a, (), iced::Theme, ()>;

    const WINDOW: Size = Size::new(1000.0, 800.0);

    /// Lays out a popover of `height` in the same tree as the last one, and
    /// gives back where it is.
    fn lay_out(tree: &mut widget::Tree, mut popover: Popover<'_>) -> Rectangle {
        tree.diff(&popover as &dyn Widget<(), iced::Theme, ()>);
        let limits = layout::Limits::new(Size::ZERO, WINDOW);
        let node = popover.layout(tree, &(), &limits);
        node.children().first().map(layout::Node::bounds).unwrap()
    }

    fn popover(height: f32, at: Point, key: bool) -> Popover<'static> {
        let content = Space::new().width(200.0).height(height);
        Anchored::new(content, Rectangle::new(at, Size::ZERO), 4.0).keep_place(key)
    }

    #[test]
    fn a_popover_that_grows_stays_where_it_opened() {
        // Near the bottom, so it opens upwards.
        let at = Point::new(100.0, 700.0);
        let mut tree = widget::Tree::empty();
        let first = lay_out(&mut tree, popover(300.0, at, false));
        assert_eq!(first.y, 396.0);
        let grown = lay_out(&mut tree, popover(340.0, at, false));
        assert_eq!(grown.position(), first.position());
        // It does not leave the window: what is in it can scroll.
        let tall = lay_out(&mut tree, popover(900.0, at, false));
        assert_eq!(tall.position(), first.position());
        assert_eq!(tall.height, WINDOW.height - first.y);
    }

    #[test]
    fn a_popover_is_placed_anew_for_another_list_or_anchor() {
        let low = Point::new(100.0, 700.0);
        let mut tree = widget::Tree::empty();
        let first = lay_out(&mut tree, popover(300.0, low, false));
        let other_list = lay_out(&mut tree, popover(100.0, low, true));
        assert_ne!(other_list.position(), first.position());
        let moved = lay_out(&mut tree, popover(100.0, Point::new(10.0, 10.0), true));
        assert_eq!(moved.position(), Point::new(14.0, 14.0));
    }
}
