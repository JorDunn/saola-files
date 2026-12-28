//! What goes between a dialog and the window behind it, so that nothing
//! there reacts to the pointer.
//!
//! A dialog is built with [`dialog`]: a dimmed backdrop, and the card in the
//! middle of it. Two things keep the pointer where it belongs.
//!
//! - The card is opaque. A press on a blank part of it does not reach the
//!   backdrop, which for some dialogs would close them.
//! - The backdrop is a shield. The card's widgets see an event first and keep
//!   what they use. Everything else ends at the shield: a press of any button,
//!   a finger, and movement. It also claims the pointer's shape, which is how
//!   an iced stack learns to draw and treat the layers below as if the pointer
//!   were elsewhere, the wheel included.
//!
//! The press has to end there although the pointer is hidden from the layers
//! below: a text field that hears any press elsewhere gives up its focus.
//!
//! Releases go through. A button or scrollbar behind that was already held
//! when the dialog appeared has to hear that it was let go.
//!
//! A question asked inline, with nothing drawn over the window, guards what
//! it is about with [`clear`], which leaves it the wheel.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::widget::{Space, container, mouse_area, opaque};
use iced::{Center, Element, Event, Fill, Length, Rectangle, Size, Vector, mouse, touch};
use midgard::{Chrome, Theme, style};

/// The layers of a modal dialog, for [`super::layers::modal`]: the dimmed
/// backdrop, and `card` in the middle of the window. A left press or a tap on
/// the backdrop sends `on_press`, for a dialog that a press outside closes.
pub fn dialog<'a, M: Clone + 'a>(
    theme: &Theme,
    on_press: Option<M>,
    card: Element<'a, M>,
) -> Vec<Element<'a, M>> {
    let card = container(opaque(card))
        .width(Fill)
        .height(Fill)
        .align_x(Center)
        .align_y(Center);
    vec![scrim(theme, on_press), card.into()]
}

fn scrim<'a, M: Clone + 'a>(theme: &Theme, on_press: Option<M>) -> Element<'a, M> {
    let backdrop = container(Space::new())
        .style(style::container::scrim(
            theme,
            Chrome::Window,
            style::container::ScrimKind::Modal,
        ))
        .width(Fill)
        .height(Fill);
    let content = match on_press {
        Some(message) => mouse_area(backdrop).on_press(message).into(),
        None => backdrop.into(),
    };
    Element::new(Shield { content })
}

/// `content`, which while `blocked` draws as with no pointer on it and takes
/// no press and no movement. The wheel still scrolls it, so that a person can
/// look through a list before answering a question about it.
///
/// It adds no node to the widget tree, so blocking loses no scroll offset.
pub fn clear<'a, M: 'a>(content: Element<'a, M>, blocked: bool) -> Element<'a, M> {
    Element::new(Clear { content, blocked })
}

struct Shield<'a, M> {
    content: Element<'a, M>,
}

/// Whether the shield keeps `event` from what is below. Movement is kept
/// wherever the pointer is, so that a held scrollbar stops following it.
fn is_swallowed(event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> bool {
    match event {
        Event::Mouse(mouse::Event::CursorMoved { .. })
        | Event::Touch(touch::Event::FingerMoved { .. }) => true,
        // `land`: the pointer counts even while the dialog's card claims it.
        Event::Mouse(mouse::Event::ButtonPressed(_)) => cursor.land().is_over(bounds),
        Event::Touch(touch::Event::FingerPressed { position, .. }) => bounds.contains(*position),
        _ => false,
    }
}

impl<M> Widget<M, iced::Theme, iced::Renderer> for Shield<'_, M> {
    fn tag(&self) -> widget::tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> widget::tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        if is_swallowed(event, layout.bounds(), cursor) {
            shell.capture_event();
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
        let interaction = self
            .content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer);
        // `None` would mean "nothing here", and the layer below would answer.
        if interaction == mouse::Interaction::None && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Idle
        } else {
            interaction
        }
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
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
}

struct Clear<'a, M> {
    content: Element<'a, M>,
    blocked: bool,
}

impl<M> Widget<M, iced::Theme, iced::Renderer> for Clear<'_, M> {
    fn tag(&self) -> widget::tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> widget::tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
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
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        let mut cursor = cursor;
        if self.blocked {
            // Presses and movement stop here; see `is_swallowed`.
            if is_swallowed(event, layout.bounds(), cursor) {
                shell.capture_event();
                return;
            }
            // The wheel needs the pointer to know what to scroll.
            if !matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
                cursor = cursor.levitate();
            }
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if self.blocked {
            return mouse::Interaction::None;
        }
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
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
        let cursor = if self.blocked {
            cursor.levitate()
        } else {
            cursor
        };
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, iced::Theme, iced::Renderer>> {
        if self.blocked {
            return None;
        }
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}
