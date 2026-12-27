//! The only place where one thing is drawn over or under another.
//!
//! iced keeps widget state (scroll offsets, text field focus, a press in
//! progress) in a tree that it matches to the view by shape. A view that is
//! the content alone while a layer is closed, and a stack or column around it
//! while open, changes shape, and all that state is thrown away: the file
//! list jumps to the top. The helpers here give the same shape either way, so
//! every layer goes through one of them.
//!
//! - [`modal`]: a dialog. Nothing typed reaches what is under it.
//! - [`over`]: anything else drawn on top (a popover).
//! - [`under`]: a strip below (status bar, notice, progress).

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::widget::{Column, Stack, column};
use iced::{Element, Event, Fill, Length, Rectangle, Size, Vector, keyboard, mouse};

/// `below` with `layers` drawn over it, lowest first: a scrim and a card, or
/// nothing at all while closed. A stack of `below` alone draws and handles
/// events as `below` would.
pub fn over<'a, M: 'a>(
    below: Element<'a, M>,
    layers: impl IntoIterator<Item = Element<'a, M>>,
) -> Element<'a, M> {
    Stack::with_children(std::iter::once(below).chain(layers)).into()
}

/// `body` with a strip under it (status bar, notice, progress), or filling
/// the space alone while there is none.
pub fn under<'a, M: 'a>(body: Element<'a, M>, strip: Option<Element<'a, M>>) -> Element<'a, M> {
    let column: Column<'a, M> = column![body];
    column.extend(strip).width(Fill).height(Fill).into()
}

/// [`over`] for a dialog: while `layer` is not empty, no key press and no
/// input method text reaches `below`. A focused field there keeps its focus
/// and what was typed, and has the keys again once the layer is gone.
///
/// Every modal is stacked with this, so a dialog needs no guard of its own.
/// Keys the dialog's own widgets don't take go on to the app's key routing,
/// which decides what a modal does with them (`App::key_route`).
pub fn modal<'a, M: 'a>(
    below: Element<'a, M>,
    layer: impl IntoIterator<Item = Element<'a, M>>,
) -> Element<'a, M> {
    let mut layer = layer.into_iter().peekable();
    let below = Behind {
        blocked: layer.peek().is_some(),
        content: below,
    };
    over(Element::new(below), layer)
}

/// Is the content, except that while `blocked` it hears no typing. It adds no
/// node to the widget tree or the layout, so blocking changes neither.
struct Behind<'a, M> {
    content: Element<'a, M>,
    blocked: bool,
}

/// Whether `event` puts something into a focused field or acts on it. A
/// released key and a changed modifier do neither, and are let through so
/// that nothing below believes Ctrl is still held.
fn is_typing(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { .. }) | Event::InputMethod(_)
    )
}

impl<M> Widget<M, iced::Theme, iced::Renderer> for Behind<'_, M> {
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
        if self.blocked && is_typing(event) {
            return;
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
        // An overlay would be drawn above the dialog and hear keys first.
        if self.blocked {
            return None;
        }
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}
