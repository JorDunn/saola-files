//! A wrapper for a button that must not be pressed by a click meant for
//! whatever was on screen a moment earlier.
//!
//! When a dialog opens, its button can appear exactly under a pointer that
//! is still busy with the last thing: the second half of a double-click on a
//! menu row then presses it unseen. This wrapper keeps the pointer from its
//! child until the pointer has been seen somewhere *else* since the wrapper
//! appeared. Someone who aims at the button satisfies that by moving to it;
//! someone still clicking in one place never does, however often or slowly
//! they click and even if the hand shakes a little. A button that must also
//! survive a first click just beside it asks for
//! [`FreshPointer::clear_of_surroundings`].
//!
//! Why not a delay: any length is a guess about the person's double-click
//! speed, a slow frame can use it up before the dialog is even visible, and
//! it would hold back people who did aim.
//!
//! Until then the child is drawn at rest, not hovered. Keyboard handling is
//! the owner's and is not affected.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Rectangle, Size, mouse, touch};

pub struct FreshPointer<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    item: (u64, usize),
    /// See [`Self::clear_of_surroundings`].
    surroundings: bool,
}

impl<'a, Message, Theme, Renderer> FreshPointer<'a, Message, Theme, Renderer> {
    pub fn new(content: impl Into<Element<'a, Message, Theme, Renderer>>) -> Self {
        Self {
            content: content.into(),
            item: (0, 0),
            surroundings: false,
        }
    }

    /// Also counts a pointer close to the child, within the child's own
    /// height of it, as not yet "somewhere else": a double tap that starts
    /// just outside the button and ends on it then presses nothing. For a
    /// button whose press can't be undone.
    pub fn clear_of_surroundings(mut self) -> Self {
        self.surroundings = true;
        self
    }

    /// Says which item of a changing list the child acts on, and its place
    /// in the list. The guard starts over when either changes: iced can hand
    /// one row's state to another, and a row that moves can come to lie under
    /// a pointer that was busy with its neighbour.
    pub fn for_item(mut self, id: u64, place: usize) -> Self {
        self.item = (id, place);
        self
    }
}

/// Kept by iced between views and dropped with the dialog, so every new
/// dialog starts unarmed.
struct State {
    /// The pointer has been seen away from the child.
    armed: bool,
    /// What the child acts on; see [`FreshPointer::for_item`].
    item: (u64, usize),
}

/// Whether the pointer is over `bounds`. `land` because a layer above may
/// have lifted the cursor off this one; where the pointer *is* still counts.
fn is_over(cursor: mouse::Cursor, bounds: Rectangle) -> bool {
    cursor.land().is_over(bounds)
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for FreshPointer<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<State>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State {
            armed: false,
            item: self.item,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        if state.item != self.item {
            *state = State {
                armed: false,
                item: self.item,
            };
            // Drops a press that was meant for the other item.
            tree.children = self.children();
            return;
        }
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Some(child) = tree.children.first_mut() else {
            return layout::Node::new(Size::ZERO);
        };
        self.content.as_widget_mut().layout(child, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.content
                .as_widget_mut()
                .operate(child, layout, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let guarded = if self.surroundings {
            bounds.expand(bounds.height)
        } else {
            bounds
        };
        if !state.armed && !is_over(cursor, guarded) {
            state.armed = true;
        }
        let armed = state.armed;
        if !armed
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(touch::Event::FingerPressed { .. })
            )
        {
            shell.capture_event();
            return;
        }
        if let Some(child) = tree.children.first_mut() {
            let cursor = if armed {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            self.content.as_widget_mut().update(
                child, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        match tree.children.first() {
            Some(child) if tree.state.downcast_ref::<State>().armed => self
                .content
                .as_widget()
                .mouse_interaction(child, layout, cursor, viewport, renderer),
            _ => mouse::Interaction::None,
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(child) = tree.children.first() {
            self.content
                .as_widget()
                .draw(child, renderer, theme, style, layout, cursor, viewport);
        }
    }
}

impl<'a, Message, Theme, Renderer> From<FreshPointer<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(guard: FreshPointer<'a, Message, Theme, Renderer>) -> Self {
        Element::new(guard)
    }
}
