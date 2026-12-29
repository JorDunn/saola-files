//! A text field that stays in charge of the keyboard while it is open.
//!
//! iced takes the focus from a `text_input` at every left press beside it,
//! whatever is pressed: Undo, a notice, a menu row, an empty part of the
//! window. The rename field and the path editor stay open then, and what is
//! typed is lost. [`HeldField`] wraps such a field and gives the focus back
//! once the button is let go, so that no button beside a field has to.
//!
//! It waits for the release because a button acts on the release: only then
//! does the view know whether the click opened a menu or a dialog, or closed
//! the field.
//!
//! A press on the files or between them is the one that does take the
//! keyboard away from a name field: the person turned to the listing. That
//! has to outlast the widget, which is made anew when its row scrolls back or
//! the view changes, so it is the view that remembers it. [`ListingPresses`]
//! and [`HeldField::on_press`] tell it.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget, tree};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::widget::text_input::{self, Value, cursor};
use iced::{Element, Event, Length, Rectangle, Size, Vector, mouse, touch, window};

/// The paragraph type the field's state is made of.
type Paragraph = <iced::Renderer as iced::advanced::text::Renderer>::Paragraph;
type FieldState = text_input::State<Paragraph>;

#[derive(Default)]
struct State {
    /// A button is down, so a click may still be about to open something.
    pressed: bool,
    /// Whether the field has had the focus since it was made.
    had_focus: bool,
    /// The cursor and selection when the focus was taken.
    taken: Option<cursor::State>,
}

/// `field`, which keeps the focus while `keeps` is true.
pub(crate) struct HeldField<'a, M> {
    field: Element<'a, M>,
    /// What the field shows, to read its cursor against.
    value: Value,
    /// Whether the keys are the field's: no menu or dialog is in front of
    /// it, and it takes text.
    keeps: bool,
    /// Sent when the field itself is pressed.
    on_press: Option<M>,
}

impl<'a, M: Clone + 'a> HeldField<'a, M> {
    /// `field` has to be a `text_input` showing `text`.
    pub(crate) fn new(field: impl Into<Element<'a, M>>, text: &str, keeps: bool) -> Self {
        HeldField {
            field: field.into(),
            value: Value::new(text),
            keeps,
            on_press: None,
        }
    }

    /// `message`, if any, is sent when the field itself is pressed.
    pub(crate) fn on_press(mut self, message: Option<M>) -> Self {
        self.on_press = message;
        self
    }

    /// The cursor, if the field has the focus.
    fn cursor_of(&self, tree: &Tree) -> Option<cursor::State> {
        let field = tree.children.first()?.state.downcast_ref::<FieldState>();
        field
            .is_focused()
            .then(|| field.cursor().state(&self.value))
    }
}

impl<M: Clone> Widget<M, iced::Theme, iced::Renderer> for HeldField<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.field)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.field));
    }

    fn size(&self) -> Size<Length> {
        self.field.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.field.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        match tree.children.first_mut() {
            Some(child) => self.field.as_widget_mut().layout(child, renderer, limits),
            None => layout::Node::new(Size::ZERO),
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.field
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
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        let before = self.cursor_of(tree);
        let Some(child) = tree.children.first_mut() else {
            return;
        };
        self.field.as_widget_mut().update(
            child, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        let after = self.cursor_of(tree);
        let state = tree.state.downcast_mut::<State>();
        state.had_focus |= after.is_some();

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                state.pressed = true;
                if after.is_some() {
                    // Pressed in the field, which puts the cursor itself.
                    state.taken = None;
                    if cursor.is_over(layout.bounds())
                        && let Some(message) = &self.on_press
                    {
                        shell.publish(message.clone());
                    }
                } else if before.is_some() {
                    state.taken = before;
                }
            }
            // A window dragged by its title bar never hears the release, but
            // the pointer leaves it.
            Event::Mouse(
                mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft,
            )
            | Event::Touch(touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. }) => {
                state.pressed = false
            }
            Event::Window(window::Event::RedrawRequested(_)) if self.keeps && !state.pressed => {
                let Some(child) = tree.children.first_mut() else {
                    return;
                };
                let field = child.state.downcast_mut::<FieldState>();
                // A field that never had the focus was made anew: the view
                // changed, or its row scrolled back.
                if !field.is_focused() && (state.taken.is_some() || !state.had_focus) {
                    field.focus();
                    state.had_focus = true;
                    shell.request_redraw();
                }
                // `focus` puts the cursor at the end, here or in a task that
                // ran before this frame.
                match state.taken.take() {
                    Some(cursor::State::Index(at)) => field.move_cursor_to(at),
                    Some(cursor::State::Selection { start, end }) => {
                        field.select_range(start, end);
                    }
                    None => {}
                }
            }
            _ => {}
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
        if let Some(child) = tree.children.first() {
            self.field
                .as_widget()
                .draw(child, renderer, theme, style, layout, cursor, viewport);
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
        match tree.children.first() {
            Some(child) => self
                .field
                .as_widget()
                .mouse_interaction(child, layout, cursor, viewport, renderer),
            None => mouse::Interaction::default(),
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, iced::Theme, iced::Renderer>> {
        self.field.as_widget_mut().overlay(
            tree.children.first_mut()?,
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, M: Clone + 'a> From<HeldField<'a, M>> for Element<'a, M> {
    fn from(held: HeldField<'a, M>) -> Self {
        Element::new(held)
    }
}

/// Finds where the widget with this id is.
struct BoundsOf(widget::Id, Option<Rectangle>);

impl widget::Operation for BoundsOf {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn widget::Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: Rectangle,
        _: &mut dyn widget::operation::Focusable,
    ) {
        if id == Some(&self.0) {
            self.1 = Some(bounds);
        }
    }
}

/// Is the listing's rows, and says when the listing is pressed beside the
/// field with the id `beside`: on a row, a tile, or between and below them.
/// It goes inside the scrollable, which keeps a press on its bar to itself.
pub(crate) struct ListingPresses<'a, M> {
    content: Element<'a, M>,
    beside: &'static str,
    on_press: Option<M>,
}

impl<'a, M: Clone + 'a> ListingPresses<'a, M> {
    /// `on_press` is `None` while nobody has to hear of it. The widget is
    /// there all the same, so that the rows keep their state.
    pub(crate) fn new(
        content: impl Into<Element<'a, M>>,
        beside: &'static str,
        on_press: Option<M>,
    ) -> Self {
        ListingPresses {
            content: content.into(),
            beside,
            on_press,
        }
    }
}

impl<M: Clone> Widget<M, iced::Theme, iced::Renderer> for ListingPresses<'_, M> {
    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> tree::State {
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
        let pressed = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. })
        );
        // The scrollable hides the pointer from what it holds while it is
        // outside, and `viewport` is the part it shows.
        if pressed
            && cursor.is_over(*viewport)
            && let Some(message) = &self.on_press
        {
            // Not drawn, the field is nowhere, and every press is beside it.
            let mut field = BoundsOf(widget::Id::new(self.beside), None);
            self.content
                .as_widget_mut()
                .operate(tree, layout, renderer, &mut field);
            if !field.1.is_some_and(|bounds| cursor.is_over(bounds)) {
                shell.publish(message.clone());
            }
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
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

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, iced::Theme, iced::Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

impl<'a, M: Clone + 'a> From<ListingPresses<'a, M>> for Element<'a, M> {
    fn from(listing: ListingPresses<'a, M>) -> Self {
        Element::new(listing)
    }
}
