//! A start through D-Bus (`skidbladnir --dbus-service`): some program asked
//! for `org.freedesktop.FileManager1` while no file manager ran, and D-Bus
//! started this process to answer.
//!
//! What to show is in the call, and D-Bus delivers the call only after
//! `integration::dbus` has claimed the name. So there is nothing to show at
//! first, and [`Service`] runs as an iced `daemon` (which opens no window by
//! itself) with two phases:
//!
//! 1. **Waiting.** No window and no [`App`]; only the D-Bus stream runs. The
//!    first request builds the `App` as if its folder had been given on the
//!    command line, and opens the one window. If no request comes within
//!    [`REQUEST_WAIT`], the process ends.
//! 2. **Open.** Everything goes to the `App`, later requests included, so
//!    they are shown in the same window. When the window closes the process
//!    ends: a daemon would otherwise run on without one.
//!
//! If another instance already runs, `integration::dbus` raises its window
//! and ends this process, as for any second start.

use std::path::Path;
use std::time::Duration;

use iced::{Element, Subscription, Task, widget::Space, window};
use saola_theme::Theme;

use skidbladnir::core::state::Store;
use skidbladnir::core::vfs::Location;
use skidbladnir::integration::dbus::{Event, Gate};
use skidbladnir::{cli::Cli, config::Config};

use super::{App, Message, session, subscription};

/// How long to wait for the request this process was started for. D-Bus
/// hands it over as soon as the name is claimed, well under a second after
/// the start. It never comes if the caller asked only for the start, or if
/// someone ran `--dbus-service` by hand.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

pub(crate) struct Service {
    /// The arguments this process was started with. They identify the D-Bus
    /// subscription, so the `App` must be given the same value (see
    /// [`Self::open`]).
    args: Cli,
    /// Shared with the `App`, like `args`.
    gate: Gate,
    phase: Phase,
}

enum Phase {
    /// Holds what the `App` will be built from. Boxed, like `App`, because
    /// both are large and an enum is as big as its biggest variant.
    Waiting(Box<Start>),
    Open(Box<App>),
}

#[derive(Clone)]
struct Start {
    config: Config,
    state: Store,
    window: window::Settings,
}

impl Service {
    pub(crate) fn new(
        config: Config,
        args: Cli,
        state: Store,
        window: window::Settings,
    ) -> (Self, Task<Message>) {
        let service = Service {
            args,
            gate: Gate::default(),
            phase: Phase::Waiting(Box::new(Start {
                config,
                state,
                window,
            })),
        };
        let give_up = Task::perform(tokio::time::sleep(REQUEST_WAIT), |()| {
            Message::ServiceRequestOverdue
        });
        (service, give_up)
    }

    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        match &mut self.phase {
            Phase::Waiting(start) => match message {
                Message::Dbus(event) => {
                    self.gate.delivered();
                    let start = (**start).clone();
                    self.open(start, event)
                }
                Message::ServiceRequestOverdue => {
                    // The names are given up first: a request that is just
                    // arriving is shown, or goes to a new start.
                    match self.gate.retire() {
                        Some(retired) => Task::perform(retired, |end| Message::Retired(None, end)),
                        None => give_up(),
                    }
                }
                Message::Retired(_, true) => give_up(),
                // Nothing else is subscribed to yet.
                _ => Task::none(),
            },
            Phase::Open(app) => {
                let closed = matches!(message, Message::Session(session::Message::Closed));
                let task = app.update(message);
                if closed {
                    Task::batch([task, iced::exit()])
                } else {
                    task
                }
            }
        }
    }

    /// The first request: builds the `App` at the place it names and opens
    /// the window.
    fn open(&mut self, start: Start, event: Event) -> Task<Message> {
        let (args, rest) = first_view(event.clone());
        let (mut app, task) = App::new(start.config, args, start.state);
        // `App` keeps its arguments as the identity of the D-Bus
        // subscription. With other arguments than ours, iced would start a
        // second D-Bus worker, which would find the name taken (by us) and
        // end the process.
        app.activation = self.args.clone();
        app.dbus_gate = self.gate.clone();
        // The command line says where to start; the request itself is then
        // handled as the running app handles it, so that what can't be shown
        // is explained the same way.
        let rest = match (rest, event) {
            (Some(event), _) => app.handle_dbus_event(event),
            (None, Event::Browse(_)) => {
                // Not `handle_dbus_event`: going to the folder the view is
                // already on would add it to the history.
                app.dbus_listing.abort();
                app.list_start_folder()
            }
            (None, event @ Event::Reveal(_)) => app.handle_dbus_event(event),
            (None, _) => Task::none(),
        };
        self.phase = Phase::Open(Box::new(app));
        let (_id, open) = window::open(start.window);
        Task::batch([open.discard(), task, rest])
    }

    pub(crate) fn view(&self, _window: window::Id) -> Element<'_, Message> {
        match &self.phase {
            Phase::Waiting(_) => Space::new().into(),
            Phase::Open(app) => app.view(),
        }
    }

    pub(crate) fn subscription(&self) -> Subscription<Message> {
        match &self.phase {
            Phase::Waiting(_) => subscription::dbus_subscription(&self.args, &self.gate),
            Phase::Open(app) => app.subscription(),
        }
    }

    pub(crate) fn theme(&self, _window: window::Id) -> iced::Theme {
        match &self.phase {
            Phase::Waiting(_) => saola_theme::to_iced_theme(&Theme::saola()),
            Phase::Open(app) => app.theme(),
        }
    }

    pub(crate) fn style(&self, theme: &iced::Theme) -> iced::theme::Style {
        saola_theme::chrome::transparent_clear(theme)
    }
}

fn give_up() -> Task<Message> {
    eprintln!("skidbladnir: started by D-Bus, but no request arrived");
    iced::exit()
}

/// The command line that shows what `event` asks for, plus the event itself
/// when the command line cannot say all of it.
fn first_view(event: Event) -> (Cli, Option<Event>) {
    let folder = |path: &Path| Cli {
        target: Some(path.as_os_str().to_owned()),
        ..Cli::default()
    };
    // `/` is an item without a parent to show it in, so it is browsed.
    let item = |path: &Path| match path.file_name() {
        Some(_) => Cli {
            select: Some(path.to_owned()),
            ..Cli::default()
        },
        None => folder(path),
    };
    match event {
        Event::Browse(location) if location.is_local() => (folder(&location.path), None),
        Event::Reveal(location) if location.is_local() => (item(&location.path), None),
        // The dialog opens over the folder that holds the (first) item.
        Event::Properties(locations) => {
            let args = locations
                .iter()
                .find(|location| Location::is_local(location))
                .map(|location| item(&location.path))
                .unwrap_or_default();
            (args, Some(Event::Properties(locations)))
        }
        // The call named nothing readable: an ordinary start.
        Event::Raise => (Cli::default(), None),
        // A server: the connect dialog asks over the usual start folder.
        remote => (Cli::default(), Some(remote)),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use futures::{FutureExt, StreamExt};
    use iced_test::runtime::{Action, task, window::Action as WindowAction};

    use super::*;

    fn service() -> Service {
        let args = Cli {
            config_dir: Some(PathBuf::from("/nonexistent")),
            ..Cli::default()
        };
        let window = window::Settings::default();
        Service::new(Config::default(), args, Store::default(), window).0
    }

    fn app(service: &Service) -> &App {
        match &service.phase {
            Phase::Open(app) => app,
            Phase::Waiting(_) => panic!("no request was handled"),
        }
    }

    /// How many windows a task opens, and whether it ends the process.
    /// Looks only at what is ready at once, which both are.
    fn effects(task: Task<Message>) -> (usize, bool) {
        let (mut windows, mut exits) = (0, false);
        if let Some(mut stream) = task::into_stream(task) {
            while let Some(Some(action)) = stream.next().now_or_never() {
                match action {
                    Action::Window(WindowAction::Open(..)) => windows += 1,
                    Action::Exit => exits = true,
                    _ => {}
                }
            }
        }
        (windows, exits)
    }

    fn browse(path: &str) -> Message {
        Message::Dbus(Event::Browse(Location::local(path)))
    }

    #[tokio::test]
    async fn no_window_opens_before_the_first_request_and_then_only_one() {
        let mut service = service();
        assert_eq!(effects(service.update(Message::Noop)), (0, false));
        assert!(matches!(service.phase, Phase::Waiting(_)));

        assert_eq!(effects(service.update(browse("/one"))), (1, false));
        let here = |s: &Service| app(s).focused_view().map(|v| v.location().clone());
        assert_eq!(here(&service), Some(Location::local("/one")));

        // A second call that arrived during the start: same window.
        assert_eq!(effects(service.update(browse("/two"))), (0, false));
        assert_eq!(here(&service), Some(Location::local("/two")));
    }

    #[tokio::test]
    async fn a_request_that_never_comes_ends_the_process() {
        let mut service = service();
        let overdue = service.update(Message::ServiceRequestOverdue);
        assert_eq!(effects(overdue), (0, true));
    }

    #[tokio::test]
    async fn the_wait_ends_with_the_request_and_the_process_with_the_window() {
        let mut service = service();
        let _ = service.update(browse("/one"));
        let overdue = service.update(Message::ServiceRequestOverdue);
        assert_eq!(effects(overdue), (0, false));
        let closed = service.update(Message::Session(session::Message::Closed));
        assert_eq!(effects(closed), (0, true));
    }

    /// Otherwise iced restarts the D-Bus worker when the window opens.
    #[tokio::test]
    async fn the_dbus_subscription_stays_the_same_when_the_app_opens() {
        let mut service = service();
        let _ = service.update(browse("/one"));
        assert_eq!(app(&service).activation, service.args);
    }

    #[test]
    fn each_request_starts_at_the_place_it_names() {
        let target = |path: &str| Cli {
            target: Some(OsString::from(path)),
            ..Cli::default()
        };
        let select = |path: &str| Cli {
            select: Some(PathBuf::from(path)),
            ..Cli::default()
        };
        let local = |path: &str| Location::local(path);

        let browse = Event::Browse(local("/etc"));
        assert_eq!(first_view(browse), (target("/etc"), None));
        let reveal = Event::Reveal(local("/etc/fstab"));
        assert_eq!(first_view(reveal), (select("/etc/fstab"), None));
        let root = Event::Reveal(local("/"));
        assert_eq!(first_view(root), (target("/"), None));
        let properties = Event::Properties(vec![local("/etc/fstab"), local("/b")]);
        assert_eq!(
            first_view(properties.clone()),
            (select("/etc/fstab"), Some(properties))
        );
        assert_eq!(first_view(Event::Raise), (Cli::default(), None));
        let remote = Event::Browse(Location::parse("sftp://host/srv"));
        assert_eq!(first_view(remote.clone()), (Cli::default(), Some(remote)));
    }

    async fn settle(service: &mut Service, task: Task<Message>) {
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let Action::Output(message) = action {
                    tasks.push(service.update(message));
                }
            }
        }
    }

    #[tokio::test]
    async fn a_start_for_a_folder_that_does_not_exist_says_so() {
        let mut service = service();
        let gone = Location::local("/nonexistent/folder");
        let task = service.update(Message::Dbus(Event::Browse(gone.clone())));
        settle(&mut service, task).await;
        let view = app(&service).focused_view().expect("a view");
        assert_eq!(view.location(), &gone);
        assert!(view.list_failed());
    }

    #[tokio::test]
    async fn a_start_for_an_item_that_does_not_exist_says_so() {
        let mut service = service();
        let gone = std::env::temp_dir().join("skid-service-no-such-item");
        let task = service.update(Message::Dbus(Event::Reveal(Location::local(gone))));
        settle(&mut service, task).await;
        assert!(app(&service).error_notice.is_showing());
    }

    /// The end is put off while the bus names are given up
    /// (`integration::dbus` tests that part).
    #[tokio::test]
    async fn the_process_ends_only_when_the_names_were_given_up_for_good() {
        let mut service = service();
        let stay = service.update(Message::Retired(None, false));
        assert_eq!(effects(stay), (0, false));
        let end = service.update(Message::Retired(None, true));
        assert_eq!(effects(end), (0, true));
    }
}
