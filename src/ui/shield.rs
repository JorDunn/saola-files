//! What goes between a dialog and the window behind it, so that nothing
//! there reacts to the pointer.
//!
//! A shield is a layer of its own, stacked above what it guards and below the
//! dialog's card. The card's widgets see an event first and keep what they
//! use. Everything else ends at the shield: a press of any button, the wheel,
//! a finger, and movement. It also claims the pointer's shape, which is how an
//! iced stack learns to draw and treat the layers below as if the pointer were
//! elsewhere.
//!
//! Releases go through. A button or scrollbar behind that was already held
//! when the dialog appeared has to hear that it was let go.
//!
//! Every dialog uses [`scrim`]. A question asked inline, with nothing drawn
//! over the window, uses [`clear`].

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::widget::{Space, container, mouse_area};
use iced::{Element, Event, Fill, Length, Rectangle, Size, mouse, touch};
use saola_theme::{Theme, style};

/// The dimmed backdrop of a modal dialog. A left press or a tap on it sends
/// `on_press`, for a dialog that a press outside closes.
pub fn scrim<'a, M: Clone + 'a>(theme: &Theme, on_press: Option<M>) -> Element<'a, M> {
    let backdrop = container(Space::new())
        .style(style::container::scrim(
            theme,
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

/// A shield that draws nothing.
pub fn clear<'a, M: 'a>() -> Element<'a, M> {
    Element::new(Shield {
        content: Space::new().width(Fill).height(Fill).into(),
    })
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
        Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::WheelScrolled { .. }) => {
            cursor.land().is_over(bounds)
        }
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
