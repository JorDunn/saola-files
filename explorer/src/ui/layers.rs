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
use iced::advanced::{Clipboard, Shell, input_method, overlay};
use iced::widget::{Column, Stack, column};
use iced::{Element, Event, Fill, Length, Rectangle, Size, Vector, keyboard, mouse, window};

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
/// input method text reaches `below`, nothing there asks for the input
/// method, and a composition that was running is dropped. A focused field
/// there keeps its focus and what was typed, and has the keys again once the
/// layer is gone.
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

/// Is the content, except that while `blocked` it hears no typing and has no
/// use of the input method. It adds no node to the widget tree or the layout,
/// so blocking changes neither.
struct Behind<'a, M> {
    content: Element<'a, M>,
    blocked: bool,
}

/// Whether `event` puts something into a focused field or acts on it. A
/// released key and a changed modifier do neither, and are let through so
/// that nothing below believes Ctrl is still held. So are the input method
/// events that begin or end a composition without adding text: a field that
/// missed the end would go on showing the unfinished text.
fn is_typing(event: &Event) -> bool {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed { .. })
        | Event::InputMethod(input_method::Event::Commit(_)) => true,
        Event::InputMethod(input_method::Event::Preedit(content, _)) => !content.is_empty(),
        _ => false,
    }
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
        // A field draws its unfinished composition above everything, the
        // dialog included, until it hears that the input method has closed.
        // Nothing sends that just because a dialog appeared, so say it here,
        // before each frame is drawn. A shell of its own, so that the field
        // asking for a redraw in answer does not ask on every frame.
        if self.blocked && matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
            let mut unsent = Vec::new();
            self.content.as_widget_mut().update(
                tree,
                &Event::InputMethod(input_method::Event::Closed),
                layout,
                cursor,
                renderer,
                clipboard,
                &mut Shell::new(&mut unsent),
                viewport,
            );
        }
        // What the layers above have asked of the input method.
        let above = self.blocked.then(|| shell.input_method().clone());
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        // Take back what was asked from behind the dialog.
        if let Some(above) = above {
            *shell.input_method_mut() = above;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_input_method_events_that_add_text_count_as_typing() {
        let typing = |event| is_typing(&Event::InputMethod(event));
        let preedit = |text: &str| input_method::Event::Preedit(text.into(), None);
        assert!(typing(input_method::Event::Commit("a".into())));
        assert!(typing(preedit("a")));
        assert!(!typing(preedit("")));
        assert!(!typing(input_method::Event::Opened));
        assert!(!typing(input_method::Event::Closed));
    }
}
