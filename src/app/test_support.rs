//! A headless window for `App` tests (compiled only under `cfg(test)`):
//! builds the real `App::view`, feeds it real input events, and passes what
//! comes back through `App::update`, the way iced's own loop does.
//!
//! `iced_test::Simulator` borrows one view and can't be carried over an
//! `update`, so it can't show what a widget remembers between two views
//! (scroll offsets, keyboard focus, a half-finished click). This keeps
//! iced's widget-state cache between steps, so it can.

use iced::advanced::clipboard;
use iced::advanced::renderer::Headless;
use iced::advanced::widget::Id;
use iced::advanced::widget::operation::{Operation, Outcome, Scrollable, black_box};
use iced::futures::{FutureExt, StreamExt};
use iced::{Event, Pixels, Point, Rectangle, Size, Task, Vector, keyboard, mouse, window};
use iced_test::Selector;
use iced_test::runtime::user_interface::{Cache, UserInterface};
use iced_test::runtime::{Action, task};
use iced_test::selector::Candidate;

use super::{App, Message};

type Ui<'a> = UserInterface<'a, Message, iced::Theme, iced::Renderer>;

pub(super) struct Screen {
    pub(super) app: App,
    size: Size,
    cache: Cache,
    renderer: iced::Renderer,
    cursor: mouse::Cursor,
}

impl Screen {
    pub(super) fn new(app: App, width: f32, height: f32) -> Self {
        // The software renderer by name, so a machine with a GPU and one
        // without run the same code.
        let font = saola_theme::convert::ui_font(&app.theme);
        let renderer = <iced::Renderer as Headless>::new(font, Pixels(16.0), Some("tiny-skia"))
            .now_or_never()
            .flatten()
            .expect("the software renderer needs no device");
        let mut screen = Screen {
            app,
            size: Size::new(width, height),
            cache: Cache::new(),
            renderer,
            cursor: mouse::Cursor::Unavailable,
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

    fn send(&mut self, event: Event) -> Vec<Message> {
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
        // Keys no widget took go to `keyboard::listen`, as in the real loop.
        if let Event::Keyboard(key) = event
            && status == [iced::event::Status::Ignored]
        {
            messages.push(Message::Keyboard(key));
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

    /// Press and release without moving the pointer first.
    pub(super) fn click_here(&mut self, button: mouse::Button) {
        self.event(Event::Mouse(mouse::Event::ButtonPressed(button)));
        self.event(Event::Mouse(mouse::Event::ButtonReleased(button)));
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
            size: Pixels(self.app.theme.typography.size.secondary),
            line_height: Default::default(),
            font: saola_theme::convert::mono_font(&self.app.theme),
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

    /// The id of the text field that would take the next key.
    pub(super) fn focused_field(&mut self) -> Option<Id> {
        let mut find = iced::advanced::widget::operation::focusable::find_focused();
        self.with_ui(|ui, renderer| ui.operate(renderer, &mut black_box(&mut find)));
        match find.finish() {
            Outcome::Some(id) => Some(id),
            _ => None,
        }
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
}
