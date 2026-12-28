//! The directory view in a window of its own, without the file manager.
//!
//! ```text
//! cargo run -p skidbladnir-explorer --example pick -- ~/Pictures
//! ```
//!
//! Lists the given folder, or the current one. Enter or a double click on a
//! file closes the window, and so does the close button. The paths selected
//! at that moment are then printed, one per line.

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;

use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::{Element, Subscription, Task, event, window};
use midgard::{Chrome, Theme, chrome, convert, theme::Mode};
use skidbladnir_explorer::action::{Action, Shortcuts};
use skidbladnir_explorer::core::apps::AppsDb;
use skidbladnir_explorer::core::mime::MimeDb;
use skidbladnir_explorer::core::places::{self, UserDirs};
use skidbladnir_explorer::core::thumbs::ThumbCache;
use skidbladnir_explorer::core::vfs::Location;
use skidbladnir_explorer::options::ViewOptions;
use skidbladnir_explorer::ui::dirview::{self, DirectoryView};
use skidbladnir_explorer::ui::explorer::{self, ViewId, ViewIdSource};
use skidbladnir_explorer::ui::sidebar::{self, Sidebar};

/// The keys this program wants: enough to move about and choose. There is
/// none for deleting or renaming.
#[derive(Debug)]
struct PickerKeys;

impl Shortcuts for PickerKeys {
    fn resolve(&self, key: &Key, modifiers: Modifiers) -> Option<Action> {
        let Key::Named(key) = key else {
            return None;
        };
        match (key, modifiers.shift()) {
            (Named::ArrowUp, false) => Some(Action::MoveCursorUp),
            (Named::ArrowDown, false) => Some(Action::MoveCursorDown),
            (Named::ArrowUp, true) => Some(Action::ExtendSelectionUp),
            (Named::ArrowDown, true) => Some(Action::ExtendSelectionDown),
            (Named::Enter, _) => Some(Action::Descend),
            (Named::Backspace, _) => Some(Action::Ascend),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
enum Message {
    Explorer(explorer::Message),
    Keyboard(keyboard::Event),
    Drag,
    Close,
}

struct Picker {
    theme: Theme,
    sidebar: Sidebar,
    id: ViewId,
    view: DirectoryView,
    // What the view draws from. A host with several views shares one of each.
    mime: MimeDb,
    thumbs: ThumbCache,
    apps: AppsDb,
}

impl Picker {
    fn new(folder: PathBuf, home: Option<PathBuf>) -> (Self, Task<Message>) {
        let options = ViewOptions {
            shortcuts: Arc::new(PickerKeys),
            ..ViewOptions::default()
        };
        let mut places = home.map_or_else(Vec::new, |home| {
            places::build(&home, &UserDirs::load(&home), &[], &[])
        });
        // The trash has no folder view; the file manager has its own for it.
        places.retain(|place| place.location != places::trash_location());

        let id = ViewIdSource::default().alloc();
        let (view, listing) = DirectoryView::open(Location::local(folder), &options);
        let picker = Picker {
            theme: Theme::classic(Mode::Light),
            sidebar: Sidebar::new(places),
            id,
            view,
            mime: MimeDb::new(),
            thumbs: ThumbCache::new(1),
            // No installed programs, so nothing under "Open with".
            apps: AppsDb::build(&[], &[]),
        };
        (picker, directory_task(id, listing))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Explorer(explorer::Message::Directory(id, message)) if id == self.id => {
                self.update_view(message)
            }
            // For a view that has closed. There is only one here.
            Message::Explorer(explorer::Message::Directory(..)) => Task::none(),
            Message::Explorer(explorer::Message::Sidebar(message)) => {
                match self.sidebar.update(message) {
                    Some(sidebar::Event::OpenDirectory(location)) => self.go_to(location),
                    Some(sidebar::Event::ConnectRequested) | None => Task::none(),
                }
            }
            Message::Keyboard(event) => self.update_view(dirview::Message::Keyboard(event)),
            Message::Drag => window::latest().and_then(window::drag),
            Message::Close => self.finish(),
        }
    }

    fn update_view(&mut self, message: dirview::Message) -> Task<Message> {
        let (task, event) = self.view.update(message);
        let answer = match event {
            Some(dirview::Event::OpenDirectory(location)) => self.go_to(location),
            Some(dirview::Event::Activated(_)) => self.finish(),
            // Deleting, pasting, thumbnails and the rest: not done here.
            _ => Task::none(),
        };
        Task::batch([directory_task(self.id, task), answer])
    }

    fn go_to(&mut self, location: Location) -> Task<Message> {
        directory_task(self.id, self.view.navigate(location))
    }

    /// The full paths of what is selected, in alphabetical order.
    fn picked(&self) -> Vec<PathBuf> {
        let folder = self.view.location();
        let selected = self.view.selected_entries();
        let mut paths: Vec<PathBuf> = selected
            .iter()
            .map(|entry| folder.join(&entry.name).path)
            .collect();
        // They come as the folder was read, not as it is shown.
        paths.sort();
        paths
    }

    fn finish(&self) -> Task<Message> {
        print(&self.picked());
        iced::exit()
    }

    fn view(&self) -> Element<'_, Message> {
        let explorer = explorer::view(
            &self.theme,
            &self.sidebar,
            self.id,
            &self.view,
            &self.mime,
            &self.thumbs,
            &self.apps,
            false,
            Message::Explorer,
        );
        let header = chrome::window_header(
            &self.theme,
            Chrome::Window,
            "Pick files",
            Message::Close,
            Message::Drag,
            None,
        );
        chrome::window_frame(&self.theme, Chrome::Window, header, explorer)
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            self.view
                .subscription()
                .with(self.id)
                .map(|(id, message)| Message::Explorer(explorer::Message::Directory(id, message))),
            self.sidebar
                .subscription()
                .map(|message| Message::Explorer(explorer::Message::Sidebar(message))),
            // Only the keys that no text field has taken.
            event::listen_with(|event, status, _| match (event, status) {
                (iced::Event::Keyboard(key), event::Status::Ignored) => {
                    Some(Message::Keyboard(key))
                }
                _ => None,
            }),
            // The compositor's own way of closing a window.
            window::close_requests().map(|_| Message::Close),
        ])
    }
}

fn directory_task(id: ViewId, task: Task<dirview::Message>) -> Task<Message> {
    task.map(move |message| Message::Explorer(explorer::Message::Directory(id, message)))
}

/// Writes the raw bytes: a file name need not be valid UTF-8.
fn print(paths: &[PathBuf]) {
    use std::io::Write;

    let mut out = std::io::stdout().lock();
    for path in paths {
        // Nobody may be reading any more, which is no reason to panic, as
        // `println!` would.
        let _ = out.write_all(path.as_os_str().as_bytes());
        let _ = out.write_all(b"\n");
    }
}

fn main() -> iced::Result {
    let folder = std::env::args_os().nth(1).map_or(".".into(), PathBuf::from);
    // The view shows and joins paths as they are, so it needs a full one.
    let folder = std::path::absolute(&folder).unwrap_or(folder);
    let home = std::env::home_dir();

    let font = convert::ui_font(&Theme::classic(Mode::Light));
    iced::application(
        move || Picker::new(folder.clone(), home.clone()),
        Picker::update,
        Picker::view,
    )
    .title("Pick files")
    .theme(|picker: &Picker| midgard::to_iced_theme(&picker.theme, Chrome::Window))
    .style(|_, theme| chrome::transparent_clear(theme))
    .subscription(Picker::subscription)
    .default_font(font)
    .window(window::Settings {
        size: iced::Size::new(900.0, 600.0),
        decorations: false,
        transparent: true,
        // `Message::Close` prints first.
        exit_on_close_request: false,
        ..window::Settings::default()
    })
    .run()
}

#[cfg(test)]
mod tests {
    use iced::futures::StreamExt;
    use iced_test::runtime::{Action as Effect, task};

    use super::*;

    /// A picker on a folder of its own, which is removed afterwards.
    struct Test {
        folder: PathBuf,
        picker: Picker,
    }

    impl Test {
        async fn new(name: &str) -> Self {
            let name = format!("skidbladnir-pick-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            std::fs::create_dir_all(folder.join("inner")).unwrap();
            std::fs::write(folder.join("inner/deep.txt"), "").unwrap();
            std::fs::write(folder.join("one.txt"), "").unwrap();
            std::fs::write(folder.join("two.txt"), "").unwrap();
            let (picker, listing) = Picker::new(folder.clone(), None);
            let mut test = Test { folder, picker };
            test.run(listing).await;
            test
        }

        /// Carries a task out to its end, and says whether the program ended.
        async fn run(&mut self, task: Task<Message>) -> bool {
            let mut waiting = vec![task];
            let mut ended = false;
            while let Some(task) = waiting.pop() {
                let Some(mut effects) = task::into_stream(task) else {
                    continue;
                };
                while let Some(effect) = effects.next().await {
                    match effect {
                        Effect::Output(message) => waiting.push(self.picker.update(message)),
                        Effect::Exit => ended = true,
                        _ => {}
                    }
                }
            }
            ended
        }

        async fn press(&mut self, key: Named, modifiers: Modifiers) -> bool {
            let press = keyboard::Event::KeyPressed {
                key: Key::Named(key),
                modified_key: Key::Named(key),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            };
            let task = self.picker.update(Message::Keyboard(press));
            self.run(task).await
        }
    }

    impl Drop for Test {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    #[tokio::test]
    async fn the_selected_files_are_what_is_picked() {
        let mut test = Test::new("files").await;
        assert_eq!(test.picker.picked(), Vec::<PathBuf>::new());

        // Folders come first: "inner", "one.txt", "two.txt".
        assert!(!test.press(Named::ArrowDown, Modifiers::empty()).await);
        assert!(!test.press(Named::ArrowDown, Modifiers::empty()).await);
        assert!(!test.press(Named::ArrowDown, Modifiers::SHIFT).await);
        let picked = [test.folder.join("one.txt"), test.folder.join("two.txt")];
        assert_eq!(test.picker.picked(), picked);

        assert!(test.press(Named::Enter, Modifiers::empty()).await);
    }

    #[tokio::test]
    async fn enter_on_a_folder_opens_it() {
        let mut test = Test::new("folder").await;
        test.press(Named::ArrowDown, Modifiers::empty()).await;
        assert!(!test.press(Named::Enter, Modifiers::empty()).await);
        let inner = Location::local(test.folder.join("inner"));
        assert_eq!(*test.picker.view.location(), inner);

        test.press(Named::ArrowDown, Modifiers::empty()).await;
        assert_eq!(test.picker.picked(), [inner.path.join("deep.txt")]);
    }

    #[tokio::test]
    async fn the_view_is_drawn_and_a_file_can_be_clicked() {
        let mut test = Test::new("window").await;
        let messages: Vec<Message> = {
            let mut window = iced_test::simulator(test.picker.view());
            window.click("two.txt").expect("a row for the file");
            window.into_messages().collect()
        };
        for message in messages {
            let task = test.picker.update(message);
            test.run(task).await;
        }
        assert_eq!(test.picker.picked(), [test.folder.join("two.txt")]);
    }
}
