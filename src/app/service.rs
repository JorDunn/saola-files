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
use midgard::Theme;

use skidbladnir::core::state::Store;
use skidbladnir::core::vfs::Location;
use skidbladnir::integration::dbus::{Activation, Event, Gate};
use skidbladnir::{cli::Cli, config::Config};

use super::{App, Folders, Message, session, subscription};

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
    /// The person's folders, asked for when the `App` is built.
    folders: fn() -> Folders,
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
                folders: App::real_folders,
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
        let folders = (start.folders)();
        let (mut app, task) = App::new_in(start.config, args, start.state, folders);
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
            Phase::Waiting(_) => subscription::dbus_subscription(self.activation()),
            Phase::Open(app) => app.subscription(),
        }
    }

    /// What the D-Bus subscription is built from before there is an `App`.
    /// The same arguments and gate as [`App::dbus_activation`] gives later.
    fn activation(&self) -> Activation {
        Activation {
            cli: self.args.clone(),
            gate: self.gate.clone(),
        }
    }

    pub(crate) fn theme(&self, _window: window::Id) -> iced::Theme {
        match &self.phase {
            Phase::Waiting(_) => midgard::to_iced_theme(
                &Theme::classic(midgard::theme::Mode::Light),
                midgard::Chrome::Window,
            ),
            Phase::Open(app) => app.theme(),
        }
    }

    pub(crate) fn style(&self, theme: &iced::Theme) -> iced::theme::Style {
        midgard::chrome::transparent_clear(theme)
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
#[path = "../integration/private_bus.rs"]
mod private_bus;

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use futures::{FutureExt, StreamExt};
    use iced_test::runtime::{Action, task, window::Action as WindowAction};
    use skidbladnir::core::vfs::DirEvent;
    use skidbladnir::integration::dbus::{Acquired, acquire};
    use skidbladnir::keymap::Action as Action_;
    use skidbladnir::ui;

    use super::private_bus::PrivateBus;
    use super::*;

    fn service() -> Service {
        let args = Cli {
            config_dir: Some(PathBuf::from("/nonexistent")),
            ..Cli::default()
        };
        let window = window::Settings::default();
        let mut service = Service::new(Config::default(), args, Store::default(), window).0;
        // Nothing of the person's own is read or removed.
        if let Phase::Waiting(start) = &mut service.phase {
            start.folders = Folders::nowhere;
        }
        service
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

    /// Runs `task` and what follows from it. Window work is dropped.
    async fn carry_out(service: &mut Service, task: Task<Message>) {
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

    /// The window's first listing is aborted and asked for again; changes to
    /// a file must still show.
    #[tokio::test]
    async fn a_window_opened_to_browse_shows_a_file_that_grows() {
        let folder =
            std::env::temp_dir().join(format!("skidbladnir-service-grows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).expect("a temporary directory");
        std::fs::write(folder.join("a"), b"x").expect("written");
        let mut service = service();
        let opened = service.update(Message::Dbus(Event::Browse(Location::local(&folder))));
        carry_out(&mut service, opened).await;

        std::fs::write(folder.join("a"), b"xxxxx").expect("written");
        let id = app(&service).focused;
        let changed = ui::dirview::Message::Watch(vec![DirEvent::Changed("a".into())]);
        let read = service.update(crate::app::directory_message((id, changed)));
        carry_out(&mut service, read).await;

        let all = ui::dirview::Message::Action(Action_::SelectAll);
        let _ = service.update(crate::app::directory_message((id, all)));
        let view = app(&service).focused_view().expect("a view");
        let sizes: Vec<u64> = view
            .selected_entries()
            .iter()
            .map(|entry| entry.size)
            .collect();
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(sizes, [5]);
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

    #[tokio::test]
    async fn the_dbus_subscription_is_given_the_services_gate() {
        let service = service();
        // As `dbus::tests::the_dbus_subscription_is_given_the_apps_gate`.
        service.activation().gate.delivered();
        assert!(service.gate.retire().is_some());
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

    // -- ending while the bus names are held -----------------------------------

    const FILES: &str = "io.nodetwo.Midgard.Files1";
    const FDO: &str = "org.freedesktop.FileManager1";

    /// The app's side of a private bus, and a program that calls it.
    struct Served {
        app: zbus::Connection,
        events: futures::channel::mpsc::Receiver<Event>,
        caller: zbus::Connection,
    }

    /// Claims the names on `bus` for `gate`, as the subscription does on the
    /// session bus.
    async fn serve(bus: &PrivateBus, gate: &Gate) -> Served {
        let (tx, events) = futures::channel::mpsc::channel(8);
        let Acquired::Primary(app) = acquire(bus.builder(), tx, gate).await else {
            panic!("nobody else holds the name");
        };
        let caller = bus.builder().unwrap().build().await.unwrap();
        Served {
            app,
            events,
            caller,
        }
    }

    impl Served {
        /// `ShowFolders` for `path`, addressed to `to`.
        async fn call(&self, to: &str, path: &str) -> zbus::Result<()> {
            let fdo_path = "/org/freedesktop/FileManager1";
            let body = (vec![format!("file://{path}")], "");
            self.caller
                .call_method(Some(to), fdo_path, Some(FDO), "ShowFolders", &body)
                .await
                .map(drop)
        }

        /// A request the app has accepted and not yet been handed.
        async fn request(&self) {
            self.call(FDO, "/nonexistent/asked")
                .await
                .expect("accepted");
        }

        async fn next(&mut self) -> Message {
            Message::Dbus(self.events.next().await.expect("an accepted request"))
        }

        async fn names_held(&self) -> [bool; 2] {
            let bus = zbus::fdo::DBusProxy::new(&self.caller).await.unwrap();
            let mut held = [false; 2];
            for (name, held) in [FILES, FDO].into_iter().zip(&mut held) {
                *held = bus.name_has_owner(name.try_into().unwrap()).await.unwrap();
            }
            held
        }

        /// The app has ended: the names are free, and a call that was on its
        /// way to it gets an error.
        async fn assert_gone(&self) {
            assert_eq!(self.names_held().await, [false, false]);
            let own = self.app.unique_name().expect("on a bus").to_string();
            let late = self.call(&own, "/nonexistent/late").await;
            assert!(late.is_err(), "answered with success and lost");
        }
    }

    /// What became of the window and the process.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Ended {
        closed: bool,
        exited: bool,
    }

    /// Sends `message`, and runs everything it causes, as iced would.
    async fn run<S>(
        state: &mut S,
        update: fn(&mut S, Message) -> Task<Message>,
        message: Message,
    ) -> Ended {
        let mut ended = Ended::default();
        let mut tasks = vec![update(state, message)];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                match action {
                    Action::Output(message) => tasks.push(update(state, message)),
                    Action::Window(WindowAction::GetLatest(reply)) => {
                        let _ = reply.send(Some(window::Id::unique()));
                    }
                    Action::Window(WindowAction::Close(_)) => ended.closed = true,
                    Action::Exit => ended.exited = true,
                    _ => {}
                }
            }
        }
        ended
    }

    const OPEN: Ended = Ended {
        closed: false,
        exited: false,
    };
    const CLOSED: Ended = Ended {
        closed: true,
        exited: false,
    };
    const EXITED: Ended = Ended {
        closed: false,
        exited: true,
    };

    /// The header's button and the compositor's request.
    fn closings() -> [Message; 2] {
        [
            Message::Window(ui::window::Event::Close),
            Message::Session(session::Message::CloseRequested(window::Id::unique())),
        ]
    }

    #[tokio::test]
    async fn the_window_waits_for_an_accepted_request_and_then_closes() {
        for (n, close) in closings().into_iter().enumerate() {
            let Some(bus) = PrivateBus::start(&format!("close-{n}")) else {
                eprintln!("skipped: dbus-daemon is not installed");
                return;
            };
            let (mut app, _start) = App::new_in(
                Config::default(),
                Cli::default(),
                Store::default(),
                Folders::nowhere(),
            );
            let mut served = serve(&bus, &app.dbus_gate).await;
            served.request().await;

            let ended = run(&mut app, App::update, close.clone()).await;
            assert_eq!(ended, OPEN, "{close:?}");
            assert_eq!(served.names_held().await, [true, true]);

            let request = served.next().await;
            run(&mut app, App::update, request).await;
            assert_eq!(run(&mut app, App::update, close).await, CLOSED);
            served.assert_gone().await;
        }
    }

    #[tokio::test]
    async fn a_window_opened_by_dbus_waits_for_an_accepted_request_too() {
        for (n, close) in closings().into_iter().enumerate() {
            let Some(bus) = PrivateBus::start(&format!("service-{n}")) else {
                eprintln!("skipped: dbus-daemon is not installed");
                return;
            };
            let mut service = service();
            let mut served = serve(&bus, &service.gate).await;
            // The request the process was started for opens the window.
            served.request().await;
            let first = served.next().await;
            run(&mut service, Service::update, first).await;
            assert!(matches!(service.phase, Phase::Open(_)));

            served.request().await;
            let ended = run(&mut service, Service::update, close.clone()).await;
            assert_eq!(ended, OPEN, "{close:?}");

            let second = served.next().await;
            run(&mut service, Service::update, second).await;
            assert_eq!(run(&mut service, Service::update, close).await, CLOSED);
            served.assert_gone().await;
        }
    }

    #[tokio::test]
    async fn the_end_of_the_wait_shows_a_request_that_is_on_its_way() {
        let Some(bus) = PrivateBus::start("overdue") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let mut service = service();
        let mut served = serve(&bus, &service.gate).await;
        served.request().await;
        let overdue = Message::ServiceRequestOverdue;
        assert_eq!(run(&mut service, Service::update, overdue).await, OPEN);
        assert_eq!(served.names_held().await, [true, true]);
        let request = served.next().await;
        run(&mut service, Service::update, request).await;
        assert!(matches!(service.phase, Phase::Open(_)));
    }

    #[tokio::test]
    async fn the_end_of_the_wait_gives_up_the_names_before_it_exits() {
        let Some(bus) = PrivateBus::start("idle") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let mut service = service();
        let served = serve(&bus, &service.gate).await;
        let overdue = Message::ServiceRequestOverdue;
        assert_eq!(run(&mut service, Service::update, overdue).await, EXITED);
        served.assert_gone().await;
    }
}
