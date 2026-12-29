//! A headless window for `App` tests (compiled only under `cfg(test)`):
//! builds the real `App::view`, feeds it real input events, and passes what
//! comes back through `App::update`, the way iced's own loop does.
//!
//! `iced_test::Simulator` borrows one view and can't be carried over an
//! `update`, so it can't show what a widget remembers between two views
//! (scroll offsets, keyboard focus, a half-finished click). This keeps
//! iced's widget-state cache between steps, so it can.

use std::any::Any;

use iced::advanced::clipboard;
use iced::advanced::input_method::InputMethod;
use iced::advanced::renderer::Headless;
use iced::advanced::widget::Id;
use iced::advanced::widget::operation::{Focusable, Operation, Outcome, Scrollable, black_box};
use iced::futures::{FutureExt, StreamExt};
use iced::{Event, Pixels, Point, Rectangle, Size, Task, Vector, keyboard, mouse, window};
use iced_test::Selector;
use iced_test::runtime::user_interface::{Cache, State, UserInterface};
use iced_test::runtime::{Action, task};
use iced_test::selector::{Bounded, Candidate};

use skidbladnir::ui::short_window::Clip;

use super::{App, Message};

/// Makes `app` believe other file work (an undo, a rename, ...) is running,
/// for as long as the returned task is kept. Nothing runs it.
#[must_use = "dropping the task ends the work"]
pub(super) fn other_work(app: &mut App) -> Task<Message> {
    app.hold(Task::done(Message::Noop))
}

type Ui<'a> = UserInterface<'a, Message, iced::Theme, iced::Renderer>;

pub(super) struct Screen {
    pub(super) app: App,
    size: Size,
    cache: Cache,
    renderer: iced::Renderer,
    cursor: mouse::Cursor,
    /// The time every picture is drawn at. Taken before any field can have
    /// the focus: a field counts its caret's blinks from then, and
    /// `Instant` subtraction stops at zero, so the caret is always shown.
    drawn_at: std::time::Instant,
}

impl Screen {
    pub(super) fn new(app: App, width: f32, height: f32) -> Self {
        // The software renderer by name, so a machine with a GPU and one
        // without run the same code.
        let font = midgard::convert::ui_font(&app.theme);
        let renderer = <iced::Renderer as Headless>::new(font, Pixels(16.0), Some("tiny-skia"))
            .now_or_never()
            .flatten()
            .expect("the software renderer needs no device");
        Screen::drawn_by(renderer, app, width, height)
    }

    /// A window drawn by the GPU renderer, for what only its shaders do.
    /// `None` on a machine without a usable adapter.
    pub(super) fn on_gpu(app: App, width: f32, height: f32) -> Option<Self> {
        let font = midgard::convert::ui_font(&app.theme);
        // Asking for a device can take a while, so this one is waited for.
        let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
            font,
            Pixels(16.0),
            Some("wgpu"),
        ))?;
        Some(Screen::drawn_by(renderer, app, width, height))
    }

    fn drawn_by(renderer: iced::Renderer, app: App, width: f32, height: f32) -> Self {
        let mut screen = Screen {
            app,
            size: Size::new(width, height),
            cache: Cache::new(),
            renderer,
            cursor: mouse::Cursor::Unavailable,
            drawn_at: std::time::Instant::now(),
        };
        screen.redraw();
        screen
    }

    /// Runs `act` on the current view, keeping its widget state.
    fn with_ui<T>(&mut self, act: impl FnOnce(&mut Ui<'_>, &mut iced::Renderer) -> T) -> T {
        let cache = std::mem::take(&mut self.cache);
        let mut ui = Ui::build(self.app.view(), self.size, cache, &mut self.renderer);
        let result = act(&mut ui, &mut self.renderer);
        self.cache = ui.into_cache();
        result
    }

    /// One event, and what it sends, without carrying any of it out.
    pub(super) fn send(&mut self, event: Event) -> Vec<Message> {
        let cursor = self.cursor;
        let mut messages = Vec::new();
        let status = self.with_ui(|ui, renderer| {
            ui.update(
                std::slice::from_ref(&event),
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut messages,
            )
            .1
        });
        // The app hears of keys as in the real loop.
        if let [status] = status[..] {
            messages.extend(super::escape::heard(event, status, window::Id::unique()));
        }
        messages
    }

    /// One event, everything it causes, and the frame drawn afterwards.
    pub(super) fn event(&mut self, event: Event) {
        for message in self.send(event) {
            self.update(message);
        }
        self.redraw();
    }

    fn redraw(&mut self) {
        // Drawing can itself produce messages; the loop bound only guards
        // against a test that never settles.
        for _ in 0..8 {
            let now = std::time::Instant::now();
            let messages = self.send(Event::Window(window::Event::RedrawRequested(now)));
            if messages.is_empty() {
                return;
            }
            for message in messages {
                self.update(message);
            }
        }
    }

    pub(super) fn update(&mut self, message: Message) {
        let task = self.app.update(message);
        self.run(task);
    }

    /// Carries out what a task can do at once: widget operations (focus,
    /// scrolling) and ready messages. Anything that has to wait is dropped.
    pub(super) fn run(&mut self, task: Task<Message>) {
        let Some(mut stream) = task::into_stream(task) else {
            return;
        };
        while let Some(Some(action)) = stream.next().now_or_never() {
            match action {
                Action::Output(message) => self.update(message),
                Action::Widget(operation) => {
                    let mut next = Some(operation);
                    while let Some(mut operation) = next.take() {
                        self.with_ui(|ui, renderer| ui.operate(renderer, operation.as_mut()));
                        if let Outcome::Chain(chained) = operation.finish() {
                            next = Some(chained);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn move_to(&mut self, position: Point) {
        self.cursor = mouse::Cursor::Available(position);
        self.event(Event::Mouse(mouse::Event::CursorMoved { position }));
    }

    /// A finger's event, with the pointer where the finger is.
    pub(super) fn touch(&mut self, event: iced::touch::Event) {
        let (iced::touch::Event::FingerPressed { position, .. }
        | iced::touch::Event::FingerMoved { position, .. }
        | iced::touch::Event::FingerLifted { position, .. }
        | iced::touch::Event::FingerLost { position, .. }) = event;
        self.cursor = mouse::Cursor::Available(position);
        self.event(Event::Touch(event));
    }

    /// Takes the pointer out of the window.
    pub(super) fn leave(&mut self) {
        self.cursor = mouse::Cursor::Unavailable;
        self.event(Event::Mouse(mouse::Event::CursorLeft));
    }

    /// The shape of the pointer where it is now.
    pub(super) fn shape_under_pointer(&mut self) -> mouse::Interaction {
        let cursor = self.cursor;
        let event = Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
        self.with_ui(|ui, renderer| {
            let (state, _) = ui.update(
                std::slice::from_ref(&event),
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            match state {
                State::Updated {
                    mouse_interaction, ..
                } => mouse_interaction,
                State::Outdated => mouse::Interaction::None,
            }
        })
    }

    /// What a frame drawn now asks of the input method, the composing text
    /// it would draw over the window included.
    pub(super) fn input_method(&mut self) -> InputMethod {
        let cursor = self.cursor;
        let event = Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
        self.with_ui(|ui, renderer| {
            let (state, _) = ui.update(
                std::slice::from_ref(&event),
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            match state {
                State::Updated { input_method, .. } => input_method,
                State::Outdated => InputMethod::Disabled,
            }
        })
    }

    /// The window as drawn, for comparing one moment with another.
    pub(super) fn drawn(&mut self) -> Vec<u8> {
        self.picture().pixels
    }

    /// Press and release without moving the pointer first.
    pub(super) fn click_here(&mut self, button: mouse::Button) {
        self.event(Event::Mouse(mouse::Event::ButtonPressed(button)));
        self.event(Event::Mouse(mouse::Event::ButtonReleased(button)));
    }

    /// The messages a click where the pointer is sends. They are not passed
    /// on.
    pub(super) fn messages_of_a_click(&mut self) -> Vec<Message> {
        let button = mouse::Button::Left;
        [
            mouse::Event::ButtonPressed(button),
            mouse::Event::ButtonReleased(button),
        ]
        .into_iter()
        .flat_map(|event| self.send(Event::Mouse(event)))
        .collect()
    }

    /// Moves to the middle of the widget showing exactly `text` and clicks.
    pub(super) fn click(&mut self, text: &str) {
        let target = self
            .find(text)
            .unwrap_or_else(|| panic!("{text:?} is not on screen"));
        self.move_to(target.center());
        self.click_here(mouse::Button::Left);
    }

    pub(super) fn press(&mut self, named: keyboard::key::Named, modifiers: keyboard::Modifiers) {
        self.event(Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }));
    }

    /// Every text laid out that starts with `prefix`, with where it is,
    /// seen or scrolled away, in drawing order.
    pub(super) fn texts_starting(&mut self, prefix: &str) -> Vec<(Rectangle, String)> {
        struct Texts<'a>(&'a str, Vec<(Rectangle, String)>);
        impl Operation for Texts<'_> {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
                if text.starts_with(self.0) {
                    self.1.push((bounds, text.to_owned()));
                }
            }
        }
        let mut texts = Texts(prefix, Vec::new());
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut texts));
        texts.1
    }

    /// The bounds of every container, as laid out.
    pub(super) fn containers(&mut self) -> Vec<Rectangle> {
        struct Boxes(Vec<Rectangle>);
        impl Operation for Boxes {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn container(&mut self, _id: Option<&Id>, bounds: Rectangle) {
                self.0.push(bounds);
            }
        }
        let mut boxes = Boxes(Vec::new());
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut boxes));
        boxes.0
    }

    /// The smallest box as wide as a strip, and at least `height` tall, that
    /// holds all of `inner`.
    pub(super) fn strip_around(&mut self, inner: Rectangle, height: f32) -> Option<Rectangle> {
        let half = self.size.width / 2.0;
        self.containers()
            .into_iter()
            .filter(|b| b.width > half && b.height >= height && inner.is_within(b))
            .min_by(|a, b| a.height.total_cmp(&b.height))
    }

    /// Where `text` is drawn, whole or in part inside the window.
    pub(super) fn find(&mut self, text: &str) -> Option<Rectangle> {
        // Spelled out because `str` has a `find` of its own.
        let mut find = Selector::find(text);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(Some(found)) => found.visible_bounds(),
            _ => None,
        }
    }

    // Only the server-name tests (feature "sftp") measure text.
    #[cfg(feature = "sftp")]
    /// The laid-out bounds of the text exactly `text`, and the part of them
    /// inside the window and its scrollables.
    pub(super) fn find_bounds(&mut self, text: &str) -> Option<(Rectangle, Option<Rectangle>)> {
        let wanted = text.to_owned();
        let mut find = Selector::find(move |candidate: Candidate<'_>| match candidate {
            Candidate::Text {
                content,
                bounds,
                visible_bounds,
                ..
            } if content == wanted => Some((bounds, visible_bounds)),
            _ => None,
        });
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(found) => found,
            _ => None,
        }
    }

    // Only the server-name tests (feature "sftp") measure text.
    #[cfg(feature = "sftp")]
    /// The room `text` takes in the small monospace style when wrapped by
    /// character to `width`.
    pub(super) fn mono_size(&self, text: &str, width: f32) -> Size {
        use iced::advanced::text::{Paragraph, Renderer, Text, Wrapping};
        <iced::Renderer as Renderer>::Paragraph::with_text(Text {
            content: text,
            bounds: Size::new(width, f32::INFINITY),
            size: Pixels(self.app.theme.typography.roles.secondary.size),
            line_height: Default::default(),
            font: midgard::convert::mono_font(&self.app.theme),
            align_x: Default::default(),
            align_y: iced::alignment::Vertical::Top,
            shaping: Default::default(),
            wrapping: Wrapping::Glyph,
        })
        .min_bounds()
    }

    /// Where the first text starting with `prefix` is drawn, inside the
    /// window. For text whose exact wording depends on the layout.
    pub(super) fn find_starting(&mut self, prefix: &str) -> Option<Rectangle> {
        let prefix = prefix.to_owned();
        let mut find = Selector::find(move |candidate: Candidate<'_>| match candidate {
            Candidate::Text {
                content,
                visible_bounds,
                ..
            } if content.starts_with(&prefix) => visible_bounds,
            _ => None,
        });
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(found) => found,
            _ => None,
        }
    }

    /// What the text starting with `prefix` says, as far as it is laid out.
    pub(super) fn content_starting(&mut self, prefix: &str) -> Option<String> {
        let prefix = prefix.to_owned();
        let mut find = Selector::find(move |candidate: Candidate<'_>| match candidate {
            Candidate::Text { content, .. } if content.starts_with(&prefix) => {
                Some(content.to_owned())
            }
            _ => None,
        });
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(found) => found,
            _ => None,
        }
    }

    /// Every text starting with `prefix` that is inside the window by more
    /// than a sliver.
    pub(super) fn texts_on_screen(&mut self, prefix: &str) -> Vec<String> {
        struct Texts<'a>(&'a str, Vec<(Rectangle, String)>);
        impl Operation for Texts<'_> {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
                if text.starts_with(self.0) {
                    self.1.push((bounds, text.to_owned()));
                }
            }
        }
        let mut texts = Texts(prefix, Vec::new());
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut texts));
        // Layout coordinates: take the listing's scroll offset off.
        let (listing, offset) = *self.scrollables().last().expect("a listing");
        texts
            .1
            .into_iter()
            .filter(|(bounds, _)| {
                let top = bounds.y - offset;
                (top + bounds.height).min(listing.y + listing.height) - top.max(listing.y) > 4.0
            })
            .map(|(_, text)| text)
            .collect()
    }

    /// The regions whose content is clipped to whole lines.
    pub(super) fn clips(&mut self) -> Vec<Rectangle> {
        struct Clips(Vec<Rectangle>);
        impl Operation for Clips {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
                if state.is::<Clip>() {
                    self.0.push(bounds);
                }
            }
        }
        let mut clips = Clips(Vec::new());
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut clips));
        clips.0
    }

    /// The first text starting with `prefix`: its box in the layout and all
    /// of what it says.
    pub(super) fn first_text(&mut self, prefix: &str) -> Option<(Rectangle, String)> {
        struct First<'a>(&'a str, Option<(Rectangle, String)>);
        impl Operation for First<'_> {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
                if self.1.is_none() && text.starts_with(self.0) {
                    self.1 = Some((bounds, text.to_owned()));
                }
            }
        }
        let mut first = First(prefix, None);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut first));
        first.1
    }

    /// The pointer's shape where it is now.
    pub(super) fn pointer(&mut self) -> mouse::Interaction {
        let cursor = self.cursor;
        let event = Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
        self.with_ui(|ui, renderer| {
            let (state, _) = ui.update(
                std::slice::from_ref(&event),
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            match state {
                State::Updated {
                    mouse_interaction, ..
                } => mouse_interaction,
                State::Outdated => mouse::Interaction::None,
            }
        })
    }

    /// The window as the software renderer paints it: rows of RGBA pixels.
    pub(super) fn screenshot(&mut self) -> Vec<u8> {
        self.screenshot_over(iced::Color::WHITE)
    }

    /// [`Self::screenshot`] with `behind` wherever the window lets it through.
    pub(super) fn screenshot_over(&mut self, behind: iced::Color) -> Vec<u8> {
        let (size, cursor) = (self.size, self.cursor);
        let theme = self.app.theme();
        let style = iced::advanced::renderer::Style {
            text_color: iced::Color::BLACK,
        };
        self.with_ui(|ui, renderer| {
            ui.draw(renderer, &theme, &style, cursor);
        });
        let size = Size::new(size.width as u32, size.height as u32);
        self.renderer.screenshot(size, 1.0, behind)
    }

    /// Resizes the window and draws it.
    pub(super) fn resize(&mut self, width: f32, height: f32) {
        self.size = Size::new(width, height);
        self.redraw();
    }

    /// Draws again, so that what the last change of layout asks for happens.
    pub(super) fn draw_again(&mut self) {
        self.redraw();
    }

    /// Types `typed`, one key at a time.
    pub(super) fn type_text(&mut self, typed: &str) {
        for c in typed.chars() {
            let key = keyboard::Key::Character(c.to_string().into());
            self.event(Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::default(),
                text: Some(c.to_string().into()),
                repeat: false,
            }));
        }
    }

    /// The words reported under `id` in the frame as drawn now, and where
    /// they are, in layout coordinates.
    pub(super) fn drawn_text(&mut self, id: &'static str) -> Option<(Rectangle, String)> {
        struct Of(Id, Option<(Rectangle, String)>);
        impl Operation for Of {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
                if id == Some(&self.0) {
                    self.1 = Some((bounds, text.to_owned()));
                }
            }
        }
        self.picture();
        let mut of = Of(Id::new(id), None);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut of));
        of.1
    }

    /// The pixels drawn in `area`.
    pub(super) fn pixels(&mut self, area: Rectangle) -> Vec<u8> {
        let picture = self.picture();
        let row = picture.size.width as usize * 4;
        let (left, right) = (area.x.ceil() as usize, (area.x + area.width) as usize);
        (area.y.ceil() as usize..(area.y + area.height) as usize)
            .flat_map(|y| picture.pixels[y * row + left * 4..y * row + right * 4].to_vec())
            .collect()
    }

    /// The id of the text field that would take the next key.
    pub(super) fn focused_field(&mut self) -> Option<Id> {
        let mut find = iced::advanced::widget::operation::focusable::find_focused();
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(id) => Some(id),
            _ => None,
        }
    }

    /// Gives the first field of an open dialog the keyboard focus, as two
    /// presses of Tab would: the window header's close button is the first
    /// stop.
    pub(super) fn focus_first_field(&mut self) {
        self.run(iced::widget::operation::focus_next());
        self.run(iced::widget::operation::focus_next());
    }

    /// Where the focused text field is, in layout coordinates.
    pub(super) fn focused_field_bounds(&mut self) -> Option<Rectangle> {
        struct Focused(Option<Rectangle>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
                if state.is_focused() {
                    self.0 = Some(bounds);
                }
            }
        }
        let mut focused = Focused(None);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut focused));
        focused.0
    }

    /// Where the text field with `id` is, in layout coordinates, focused or
    /// not.
    pub(super) fn field_bounds(&mut self, id: &'static str) -> Option<Rectangle> {
        struct Of(Id, Option<Rectangle>);
        impl Operation for Of {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                if id == Some(&self.0) {
                    self.1 = Some(bounds);
                }
            }
        }
        let mut of = Of(Id::new(id), None);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut of));
        of.1
    }

    /// Where the text field with the focus is, in layout coordinates.
    pub(super) fn focused_bounds(&mut self) -> Option<Rectangle> {
        struct Focused(Option<Rectangle>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                _id: Option<&Id>,
                bounds: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if state.is_focused() {
                    self.0 = Some(bounds);
                }
            }
        }
        let mut focused = Focused(None);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut focused));
        focused.0
    }

    /// How far down each scrollable is, in drawing order.
    pub(super) fn scroll_offsets(&mut self) -> Vec<f32> {
        self.scrollables().iter().map(|(_, y)| *y).collect()
    }

    /// Where each scrollable is in the window, in drawing order.
    pub(super) fn scroll_bounds(&mut self) -> Vec<Rectangle> {
        self.scrollables()
            .iter()
            .map(|(bounds, _)| *bounds)
            .collect()
    }

    /// The box, of the given height, of the widget that shows `text`: a
    /// list row or grid tile. Whole even when scrolled out of the window,
    /// and in layout coordinates, so subtract the scroll offset to get
    /// where it is drawn.
    pub(super) fn item_bounds(&mut self, text: &str, height: f32) -> Option<Rectangle> {
        #[derive(Default)]
        struct Boxes {
            containers: Vec<Rectangle>,
            texts: Vec<(Rectangle, String)>,
        }
        impl Operation for Boxes {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn container(&mut self, _id: Option<&Id>, bounds: Rectangle) {
                self.containers.push(bounds);
            }
            fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
                self.texts.push((bounds, text.to_owned()));
            }
        }
        let mut boxes = Boxes::default();
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut boxes));
        let label = boxes.texts.iter().find(|(_, content)| content == text)?.0;
        boxes
            .containers
            .into_iter()
            .find(|b| (b.height - height).abs() < 0.01 && b.contains(label.center()))
    }

    fn scrollables(&mut self) -> Vec<(Rectangle, f32)> {
        struct Scrollables(Vec<(Rectangle, f32)>);
        impl Operation for Scrollables {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn scrollable(
                &mut self,
                _id: Option<&Id>,
                bounds: Rectangle,
                _content_bounds: Rectangle,
                translation: Vector,
                _state: &mut dyn Scrollable,
            ) {
                self.0.push((bounds, translation.y));
            }
        }
        let mut found = Scrollables(Vec::new());
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut found));
        found.0
    }

    /// Where the text `text` is laid out, visible or not. The lowest one, if
    /// there are more: a dialog's button can repeat its title.
    pub(super) fn text_bounds(&mut self, text: &str) -> Option<Rectangle> {
        let mut find = Selector::find_all(text);
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(found) => found
                .iter()
                .map(Bounded::bounds)
                .max_by(|a, b| a.y.total_cmp(&b.y)),
            _ => None,
        }
    }

    /// Whether text comes out at all. On a machine without fonts most of it
    /// is laid out but drawn blank, the window's title included.
    pub(super) fn draws_text(&mut self) -> bool {
        let title = self.find("Files").expect("the window's title");
        let (darkest, lightest) = self.picture().extremes(title);
        darkest < lightest / 3
    }

    /// True if any pixel of the window as drawn is exactly `color`.
    pub(super) fn draws_color(&mut self, color: iced::Color) -> bool {
        let wanted = color.into_rgba8();
        self.picture()
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3] == wanted[..3])
    }

    /// The window as drawn: rows of red, green, blue, alpha.
    fn picture(&mut self) -> Picture {
        let theme = self.app.theme();
        let style = iced::advanced::renderer::Style {
            text_color: iced::Color::BLACK,
        };
        let cursor = self.cursor;
        let size = Size::new(self.size.width as u32, self.size.height as u32);
        // A button learns that the pointer is over it from a redraw, and
        // forgets with the view: without one here nothing would light up.
        // What the redraw would send was dealt with by [`Self::redraw`].
        let redraw = Event::Window(window::Event::RedrawRequested(self.drawn_at));
        let pixels = self.with_ui(|ui, renderer| {
            let _ = ui.update(
                std::slice::from_ref(&redraw),
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            ui.draw(renderer, &theme, &style, cursor);
            renderer.screenshot(size, 1.0, iced::Color::BLACK)
        });
        Picture { size, pixels }
    }

    /// Panics unless a person can read `text` whole: every line of it is
    /// inside the window, drawn, over a ground that is not dimmed, with
    /// nothing on top. `ground` is about the colour behind it.
    pub(super) fn assert_readable(&mut self, text: &str, ground: iced::Color, when: &str) {
        let bounds = self
            .text_bounds(text)
            .unwrap_or_else(|| panic!("{when}: {text:?} is not there"));
        let window = Rectangle::with_size(self.size);
        assert!(bounds.is_within(&window), "{when}: {bounds:?} is cut off");
        // Squeezed text is laid out in less height than it needs. A window
        // of the same width and plenty of height says how much that is.
        let size = self.size;
        self.resize(size.width, 2000.0);
        let needed = self.text_bounds(text).map(|bounds| bounds.height);
        self.resize(size.width, size.height);
        assert_eq!(needed, Some(bounds.height), "{when}: lines are missing");

        let draws_text = self.draws_text();
        let picture = self.picture();
        let line = 16.0_f32.min(bounds.height);
        let last_line = Rectangle {
            y: bounds.y + bounds.height - line,
            height: line,
            ..bounds
        };
        for (part, area) in [("text", bounds), ("last line", last_line)] {
            let (darkest, lightest) = picture.extremes(area);
            let [r, g, b, _] = ground.into_rgba8();
            let ground = u32::from(r) + u32::from(g) + u32::from(b);
            // A strip may tint its ground a little; the scrim behind a dialog
            // takes more than half of the light.
            assert!(
                lightest * 10 >= ground * 9,
                "{when}: the {part} is dimmed or covered"
            );
            assert!(
                !draws_text || darkest < ground / 3,
                "{when}: the {part} is not drawn"
            );
        }
    }
}

pub(super) struct Picture {
    size: Size<u32>,
    pixels: Vec<u8>,
}

impl Picture {
    /// The darkest and the lightest pixel in `area`, as red + green + blue.
    fn extremes(&self, area: Rectangle) -> (u32, u32) {
        let (mut darkest, mut lightest) = (u32::MAX, 0);
        for y in area.y.ceil() as u32..(area.y + area.height) as u32 {
            for x in area.x.ceil() as u32..(area.x + area.width) as u32 {
                let at = ((y * self.size.width + x) * 4) as usize;
                let light = self.pixels[at..at + 3].iter().map(|c| u32::from(*c)).sum();
                darkest = darkest.min(light);
                lightest = lightest.max(light);
            }
        }
        (darkest, lightest)
    }
}
