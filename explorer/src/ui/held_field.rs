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
//! keyboard away from a name field: the person turned to the listing
//! ([`HeldField::in_listing`]).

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
    /// Whether the field is a row or tile of the listing.
    in_listing: bool,
}

impl<'a, M: 'a> HeldField<'a, M> {
    /// `field` has to be a `text_input` showing `text`.
    pub(crate) fn new(field: impl Into<Element<'a, M>>, text: &str, keeps: bool) -> Self {
        HeldField {
            field: field.into(),
            value: Value::new(text),
            keeps,
            in_listing: false,
        }
    }

    /// For a field inside the listing's scrollable: a press elsewhere in
    /// what that shows leaves the field without the keys.
    pub(crate) fn in_listing(mut self) -> Self {
        self.in_listing = true;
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

impl<M> Widget<M, iced::Theme, iced::Renderer> for HeldField<'_, M> {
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
                // A scrollable hides the pointer from what it holds while it
                // is outside, and `viewport` is the part it shows.
                let listing = self.in_listing && cursor.is_over(*viewport);
                if after.is_some() || listing {
                    // Pressed in the field, which puts the cursor itself, or
                    // in the listing.
                    state.taken = None;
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

impl<'a, M: 'a> From<HeldField<'a, M>> for Element<'a, M> {
    fn from(held: HeldField<'a, M>) -> Self {
        Element::new(held)
    }
}
