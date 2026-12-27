//! The connect-to-server dialog (Stage 14): opening it, submitting a
//! `ConnectRequest`, its host-key/auth prompts, and the connect
//! attempt's event stream.

use std::ffi::OsStr;

use iced::Task;

use core::failure::{Cause, Failure, Operation};
use core::fs::entry::EntryKind;
use core::remote;
use core::vfs::{Backend, Location, VfsError};
use skidbladnir::{config, core, modules, tr, ui};
use ui::display_name::readable;

use super::{App, Message};

/// Why a connect dialog is open, and so what happens when the attempt ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arrival {
    /// Asked for in the window (sidebar, typed path, Connect button).
    Dialog,
    /// An address from outside: browse a folder, or reveal a file.
    Open,
    /// An address from outside, to be selected in its parent.
    Reveal,
}

/// See `App::pending_connect`'s doc comment.
pub(super) struct PendingConnect {
    pub(super) connect: ui::dialogs::connect::Connect,
    arrival: Arrival,
    /// `None` once the attempt reaches a terminal state (`Connected` or
    /// `Failed`) — clearing it is what stops `App::subscription`'s
    /// `connect_sub` binding, the same "`Option` doubles as the
    /// subscription gate" shape `active_op`/`pending_properties.
    /// size_request` already take.
    pub(super) request: Option<remote::ConnectRequest>,
    /// Set while `connect.phase` is `Phase::HostKey` — the reply channel
    /// `Message::Connect(connect::Message::HostKeyDecided(..))`'s handler
    /// sends the human's answer down. CLAUDE.md's capacity-1 reply-channel
    /// pattern (`core::fs::ops`'s conflict prompts).
    host_key_reply: Option<futures::channel::mpsc::Sender<bool>>,
    /// Set while `connect.phase` is `Phase::Auth` — same pattern as
    /// `host_key_reply`, for `Message::Connect(connect::Message::
    /// AuthSubmitted/AuthSkipped)`.
    auth_reply: Option<futures::channel::mpsc::Sender<Option<String>>>,
}

impl App {
    /// `sidebar::Event::ConnectRequested`'s handling and `Self::
    /// navigate_active`'s auto-connect path (Stage 14): opens the connect
    /// dialog. `prefill_uri` seeds the URI field (a clicked sidebar server
    /// row's own location, stringified — `None` for the sidebar's plain
    /// "Connect to Server…" button, which starts blank). `auto_start`
    /// skips straight past `Phase::Entering` into `Self::start_connect` —
    /// the sidebar-row path, where there's nothing left for the human to
    /// type; the "Connect to Server…" button path leaves `Phase::Entering`
    /// showing so the human can actually enter something. Replaces
    /// (rather than stacks behind) any connect dialog already open,
    /// cancelling its in-flight attempt first — same posture `Self::
    /// open_properties` already takes for a second properties request.
    pub(super) fn open_connect_dialog(
        &mut self,
        prefill_uri: Option<String>,
        auto_start: bool,
    ) -> Task<Message> {
        self.close_connect_dialog();

        let uri = prefill_uri.unwrap_or_default();
        // The saved-servers list the dialog offers to pick from is read
        // straight off the sidebar's already-built `Place` list (filtered
        // to `PlaceKind::Server`) rather than a second copy of `Config::
        // servers` kept on `App` — `core::places::build` already turned
        // each `SavedServer` into exactly the `(label, uri)` pair this
        // dialog wants to show, and re-deriving it here keeps there being
        // one source of truth for "what servers does this session know
        // about".
        let servers: Vec<config::SavedServer> = self
            .sidebar
            .places()
            .iter()
            .filter(|place| place.kind == core::places::PlaceKind::Server)
            .map(|place| config::SavedServer {
                name: place.label.clone(),
                uri: place.location.to_string(),
            })
            .collect();

        self.pending_connect = Some(PendingConnect {
            connect: ui::dialogs::connect::Connect::new(uri.clone(), servers),
            request: None,
            arrival: Arrival::Dialog,
            host_key_reply: None,
            auth_reply: None,
        });

        if auto_start {
            self.start_connect(uri)
        } else {
            Task::none()
        }
    }

    /// Opens an address from the command line or D-Bus. Anyone can send
    /// one, so it gets exactly the dialog's flow and nothing more: the same
    /// host-key and sign-in prompts, and only one dialog at a time. An open
    /// dialog is never replaced, so a click or a password meant for one
    /// server can't land on another. Everything turned down is said in a
    /// notice (which holds only a few, however many addresses arrive).
    pub(super) fn open_address(&mut self, location: Location, arrival: Arrival) -> Task<Message> {
        let refusal = if !names_a_server(&location) {
            Some(tr!("address-invalid"))
        } else if !remote::can_connect(&location.scheme) {
            let scheme = location.scheme.as_str();
            Some(tr!("address-unsupported", scheme = scheme))
        } else if self.remote.pooled(&location).is_some() {
            return self.arrive(location, arrival);
        } else if let Some(pending) = &self.pending_connect {
            let same = pending
                .request
                .as_ref()
                .is_some_and(|request| request.location == location);
            if same {
                return Task::none();
            }
            Some(tr!("address-busy"))
        } else {
            None
        };
        if let Some(reason) = refusal {
            self.report_address(&location, reason.into());
            return Task::none();
        }
        let uri = location.to_string();
        let task = self.open_connect_dialog(Some(uri), false);
        if let Some(pending) = self.pending_connect.as_mut() {
            pending.arrival = arrival;
        }
        Task::batch([task, self.begin_connect(location)])
    }

    /// Says in a notice why an address was not opened.
    fn report_address(&mut self, location: &Location, cause: Cause) {
        let address = readable(OsStr::new(&location.to_string()));
        self.report_new(Operation::Open, vec![Failure::new(address, cause)]);
    }

    /// Goes to an address whose server is connected. Browsing has to look
    /// first, because a file is shown in its folder.
    fn arrive(&mut self, location: Location, arrival: Arrival) -> Task<Message> {
        self.address_seq += 1;
        let seq = self.address_seq;
        self.trash_active = false;
        let named = location.path.file_name().is_some();
        match arrival {
            Arrival::Open if named => Task::perform(is_file(location), move |(location, file)| {
                Message::AddressProbed(seq, location, file)
            }),
            Arrival::Reveal if named => self.show_in_parent(location),
            _ => self.navigate_active(location),
        }
    }

    fn show_in_parent(&mut self, location: Location) -> Task<Message> {
        let (Some(parent), Some(name)) = (location.parent(), location.path.file_name()) else {
            return self.navigate_active(location);
        };
        let task = self.navigate_active(parent);
        if let Some(view) = ui::explorer::find_mut(&mut self.views, self.focused) {
            view.select_when_listed(name.to_os_string());
        }
        task
    }

    /// `Message::AddressProbed`'s handling. Dropped when a later address
    /// has arrived, or the person has gone to the Trash meanwhile.
    pub(super) fn handle_address_probed(
        &mut self,
        seq: u64,
        location: Location,
        is_file: bool,
    ) -> Task<Message> {
        if seq != self.address_seq || self.trash_active {
            Task::none()
        } else if is_file {
            self.show_in_parent(location)
        } else {
            self.navigate_active(location)
        }
    }

    /// Submits `uri` as a [`remote::ConnectRequest`] and moves the open
    /// connect dialog into `Phase::Connecting` — `ui::dialogs::connect::
    /// Message::ConnectRequested`'s handling, and `Self::
    /// open_connect_dialog`'s auto-start path. A `uri` that doesn't parse
    /// to a remote location (`Location::parse` degrades anything without
    /// a recognized `scheme://` prefix to a bare local path — see that
    /// function's own doc comment) fails immediately with a worded
    /// `Phase::Failed`, before ever touching `core::remote` — there is
    /// nothing for a connection manager to connect *to* for a plain local
    /// path.
    fn start_connect(&mut self, uri: String) -> Task<Message> {
        self.begin_connect(Location::parse(&uri))
    }

    fn begin_connect(&mut self, location: Location) -> Task<Message> {
        let Some(pending) = self.pending_connect.as_mut() else {
            return Task::none();
        };
        if location.is_local() {
            pending.connect.phase = ui::dialogs::connect::Phase::Failed(tr!("connect-enter-uri"));
            return Task::none();
        }

        // `location` has no password left in it; show that, not what was
        // typed.
        pending.connect.uri = location.to_string();
        pending.connect.server = location
            .authority
            .as_ref()
            .map(|authority| readable(OsStr::new(&format!("{}://{authority}", location.scheme))));
        let id = self.connect_ids.alloc();
        pending.connect.phase = ui::dialogs::connect::Phase::Connecting;
        pending.request = Some(remote::ConnectRequest::new(id, location));
        Task::none()
    }

    /// Closes the connect dialog, if one is open — cancels any in-flight
    /// `ConnectRequest` first (same "cancel, then let the engine notice on
    /// its own" posture `Self::close_properties`/`Message::Progress::
    /// CancelRequested` already take), and `try_send`s a negative answer
    /// down whichever prompt reply channel is currently open. A dropped
    /// reply sender would eventually make the awaiting `.await` on the
    /// handshake task's side fail too, but doing it explicitly here means
    /// that task notices immediately rather than only on its next poll.
    fn close_connect_dialog(&mut self) {
        let Some(pending) = self.pending_connect.take() else {
            return;
        };
        if let Some(request) = pending.request {
            request.request_cancel();
        }
        if let Some(mut reply) = pending.host_key_reply {
            let _ = reply.try_send(false);
        }
        if let Some(mut reply) = pending.auth_reply {
            let _ = reply.try_send(None);
        }
    }

    /// `Message::Connect`'s handling — every button/field in `ui::dialogs::
    /// connect` funnels through here.
    pub(super) fn handle_connect_message(
        &mut self,
        message: ui::dialogs::connect::Message,
    ) -> Task<Message> {
        use ui::dialogs::connect::{Message as ConnectMessage, Phase};
        match message {
            ConnectMessage::UriChanged(uri) | ConnectMessage::ServerPicked(uri) => {
                if let Some(pending) = self.pending_connect.as_mut() {
                    pending.connect.uri = uri;
                }
                Task::none()
            }
            ConnectMessage::ConnectRequested => {
                let uri = self
                    .pending_connect
                    .as_ref()
                    .map(|pending| pending.connect.uri.clone())
                    .unwrap_or_default();
                self.start_connect(uri)
            }
            ConnectMessage::CancelRequested => {
                let abandoned = self.pending_connect.as_ref().and_then(|pending| {
                    let request = pending.request.as_ref()?;
                    (pending.arrival != Arrival::Dialog).then(|| request.location.clone())
                });
                self.close_connect_dialog();
                if let Some(location) = abandoned {
                    self.report_address(&location, tr!("address-connect-cancelled").into());
                }
                Task::none()
            }
            ConnectMessage::HostKeyDecided(trust) => {
                if let Some(pending) = self.pending_connect.as_mut()
                    && let Some(mut reply) = pending.host_key_reply.take()
                {
                    let _ = reply.try_send(trust);
                    pending.connect.phase = Phase::Connecting;
                }
                Task::none()
            }
            ConnectMessage::AuthInputChanged(input) => {
                if let Some(pending) = self.pending_connect.as_mut()
                    && let Phase::Auth(_, buffer) = &mut pending.connect.phase
                {
                    *buffer = input;
                }
                Task::none()
            }
            ConnectMessage::AuthSubmitted => {
                if let Some(pending) = self.pending_connect.as_mut() {
                    let answer = match &pending.connect.phase {
                        Phase::Auth(_, buffer) => Some(buffer.clone()),
                        _ => None,
                    };
                    if let Some(mut reply) = pending.auth_reply.take() {
                        let _ = reply.try_send(answer);
                        pending.connect.phase = Phase::Connecting;
                    }
                }
                Task::none()
            }
            ConnectMessage::AuthSkipped => {
                if let Some(pending) = self.pending_connect.as_mut()
                    && let Some(mut reply) = pending.auth_reply.take()
                {
                    let _ = reply.try_send(None);
                    pending.connect.phase = Phase::Connecting;
                }
                Task::none()
            }
        }
    }

    /// `Message::ConnectEvent`'s handling — translates one raw
    /// `remote::ConnectEvent` into the open connect dialog's state,
    /// mirroring `Self::handle_op_event`/`Self::handle_size_event`'s
    /// identical split. An event from any attempt but the one the dialog
    /// is running (`id`) is dropped, its reply channel with it.
    pub(super) fn handle_connect_event(
        &mut self,
        id: remote::ConnectId,
        event: remote::ConnectEvent,
    ) -> Task<Message> {
        let Some(pending) = self.pending_connect.as_mut() else {
            return Task::none();
        };
        let Some(request) = pending.request.as_ref().filter(|request| request.id == id) else {
            return Task::none();
        };
        let location = request.location.clone();
        let arrival = pending.arrival;
        match event {
            remote::ConnectEvent::HostKeyPrompt { prompt, reply } => {
                pending.host_key_reply = Some(reply);
                pending.connect.phase = ui::dialogs::connect::Phase::HostKey(prompt);
                Task::none()
            }
            remote::ConnectEvent::AuthPrompt { stage, reply } => {
                pending.auth_reply = Some(reply);
                pending.connect.phase = ui::dialogs::connect::Phase::Auth(stage, String::new());
                Task::none()
            }
            remote::ConnectEvent::Connected => {
                // Registration into the pool already happened inside
                // `core::remote::connect` *before* this event was sent
                // (see its own doc comment) — `Self::navigate_active`'s
                // `self.remote.pooled(..)` check is guaranteed to find it.
                self.pending_connect = None;
                match arrival {
                    Arrival::Dialog => self.navigate_active(location),
                    Arrival::Open | Arrival::Reveal => self.arrive(location, arrival),
                }
            }
            remote::ConnectEvent::Failed(err) => {
                if arrival == Arrival::Dialog {
                    pending.request = None;
                    pending.connect.phase = ui::dialogs::connect::Phase::Failed(err.to_string());
                } else {
                    // Reported where it outlives the dialog, which closes
                    // so the next address is not turned away.
                    self.pending_connect = None;
                    let cause = match err {
                        // Not a dropped connection: say what happened.
                        VfsError::Unavailable { message } => message.into(),
                        err => Cause::from(err),
                    };
                    self.report_address(&location, cause);
                }
                Task::none()
            }
        }
    }
}

/// Whether the authority is one a person can read in a prompt and a server
/// can be found by: present, printable ASCII, with a host.
fn names_a_server(location: &Location) -> bool {
    location.authority.as_deref().is_some_and(|authority| {
        let host = authority.rsplit('@').next().unwrap_or_default();
        authority.chars().all(|c| c.is_ascii_graphic())
            && !host.is_empty()
            && !host.starts_with(':')
    })
}

/// [`names_a_file`] against the pooled backend.
async fn is_file(location: Location) -> (Location, bool) {
    let file = match modules::resolve(&location) {
        Some(backend) => names_a_file(backend.as_ref(), &location).await,
        None => false,
    };
    (location, file)
}

/// Whether `location` is something other than a folder. A link counts as
/// one if it lists; a path that can't be looked at counts as a folder, so
/// browsing to it shows why.
async fn names_a_file(backend: &dyn Backend, location: &Location) -> bool {
    match backend.metadata(location).await {
        Ok(entry) if entry.kind != EntryKind::Directory => {
            !(entry.is_symlink && backend.list(location).await.is_ok())
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use skidbladnir::cli;

    use super::*;

    fn app_with(target: &str) -> App {
        App::new(
            config::Config::default(),
            cli::Cli {
                target: Some(target.into()),
                ..cli::Cli::default()
            },
            core::state::Store::default(),
        )
        .0
    }

    fn app() -> App {
        App::new(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    fn here(app: &App) -> Location {
        ui::explorer::find(&app.views, app.focused)
            .expect("the focused view")
            .location()
            .clone()
    }

    fn headlines(app: &App) -> Vec<String> {
        app.error_notice
            .notices()
            .map(|notice| notice.summary().headline.clone())
            .collect()
    }

    fn browse(app: &mut App, address: &str) {
        let event = skidbladnir::integration::dbus::Event::Browse(Location::parse(address));
        let _ = app.handle_dbus_event(event);
    }

    #[cfg(feature = "sftp")]
    mod with_sftp {
        use std::sync::Arc;

        use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
        use skidbladnir::core::vfs::FakeBackend;

        use super::*;

        /// The server the open dialog is connecting to, and its attempt.
        fn pending(app: &App) -> Option<(String, remote::ConnectId)> {
            let request = app.pending_connect.as_ref()?.request.as_ref()?;
            Some((request.location.to_string(), request.id))
        }

        /// Delivers `event` for the attempt in flight.
        fn deliver(app: &mut App, event: remote::ConnectEvent) {
            let (_, id) = pending(app).expect("an attempt");
            let _ = app.handle_connect_event(id, event);
        }

        /// Ends the attempt in flight successfully.
        fn connected(app: &mut App) {
            let location = app
                .pending_connect
                .as_ref()
                .and_then(|p| p.request.as_ref())
                .map(|r| r.location.clone())
                .expect("an attempt");
            app.remote.register(&location, Arc::new(FakeBackend::new()));
            deliver(app, remote::ConnectEvent::Connected);
        }

        fn refused() -> remote::ConnectEvent {
            remote::ConnectEvent::Failed(core::vfs::VfsError::Unavailable {
                message: "host:22: the host key was not trusted".to_owned(),
            })
        }

        #[test]
        fn starting_with_an_address_connects_from_the_home_folder() {
            let app = app_with("sftp://u@host/srv");
            assert_eq!(pending(&app).expect("an attempt").0, "sftp://u@host/srv");
            assert!(here(&app).is_local());
            assert!(!here(&app).path.to_string_lossy().contains("sftp:"));
            assert!(headlines(&app).is_empty());
        }

        #[test]
        fn a_password_in_the_address_is_nowhere_in_the_dialog() {
            let app = app_with("sftp://u:hunter2@host/srv");
            let dialog = app.pending_connect.as_ref().expect("a dialog");
            assert_eq!(dialog.connect.uri, "sftp://u@host/srv");
            assert_eq!(dialog.connect.server.as_deref(), Some("sftp://u@host"));
        }

        #[test]
        fn a_refused_address_is_reported_and_the_window_stays() {
            let mut app = app_with("sftp://u@host/srv");
            let before = here(&app);
            deliver(&mut app, refused());
            assert!(app.pending_connect.is_none());
            assert_eq!(here(&app), before);
            assert_eq!(
                headlines(&app),
                ["Couldn't open “sftp://u@host/srv”: host:22: the host key was not trusted."]
            );
        }

        #[test]
        fn a_cancelled_address_is_reported() {
            let mut app = app_with("sftp://u@host/srv");
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::CancelRequested);
            assert!(app.pending_connect.is_none());
            assert_eq!(
                headlines(&app),
                ["Couldn't open “sftp://u@host/srv”: the connection was cancelled."]
            );
        }

        #[test]
        fn a_second_address_never_takes_over_an_open_prompt() {
            let mut app = app_with("sftp://u@first/");
            let (reply, mut answer) = futures::channel::mpsc::channel(1);
            let stage = remote::AuthStage::Password { user: "u".into() };
            deliver(&mut app, remote::ConnectEvent::AuthPrompt { stage, reply });
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::AuthInputChanged(
                "secret".into(),
            ));
            let attempt = pending(&app);

            browse(&mut app, "sftp://u@second/");
            assert_eq!(pending(&app), attempt);
            assert!(answer.try_recv().is_err(), "the prompt is still unanswered");
            assert_eq!(
                headlines(&app),
                [
                    "Couldn't open “sftp://u@second/”: close the connection window first, \
                  then try again."
                ]
            );
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::AuthSubmitted);
            assert_eq!(answer.try_recv().ok(), Some(Some("secret".to_owned())));
        }

        #[test]
        fn the_same_address_again_is_not_a_failure() {
            let mut app = app_with("sftp://u@host/srv");
            let attempt = pending(&app);
            browse(&mut app, "sftp://u@host/srv");
            assert_eq!(pending(&app), attempt);
            assert!(headlines(&app).is_empty());
        }

        #[test]
        fn an_event_from_an_abandoned_attempt_is_ignored() {
            let mut app = app_with("sftp://u@first/");
            let (_, old) = pending(&app).expect("an attempt");
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::CancelRequested);
            browse(&mut app, "sftp://u@second/");
            let attempt = pending(&app);
            let (reply, mut answer) = futures::channel::mpsc::channel(1);
            let stage = remote::AuthStage::Password { user: "u".into() };
            let _ =
                app.handle_connect_event(old, remote::ConnectEvent::AuthPrompt { stage, reply });
            let _ = app.handle_connect_event(old, remote::ConnectEvent::Connected);
            assert_eq!(pending(&app), attempt);
            assert!(matches!(
                app.pending_connect.as_ref().map(|p| &p.connect.phase),
                Some(ui::dialogs::connect::Phase::Connecting)
            ));
            // The reply channel is dropped, so the old handshake gives up.
            assert_eq!(answer.try_recv().ok(), None);
        }

        #[test]
        fn a_connected_address_opens_it() {
            let mut app = app_with("sftp://u@host/");
            connected(&mut app);
            assert!(app.pending_connect.is_none());
            assert_eq!(here(&app), Location::parse("sftp://u@host/"));
        }

        fn entry(name: &str) -> FileEntry {
            FileEntry {
                name: name.into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                mode: None,
                is_symlink: false,
            }
        }

        /// Lists the current folder with `names` and returns what is selected.
        fn selected_after_listing(app: &mut App, names: &[&str]) -> Vec<std::ffi::OsString> {
            let listing = names.iter().map(|name| entry(name)).collect();
            let message = ui::dirview::Message::Listed(here(app), Ok(listing));
            let _ = app.update_view(app.focused, message);
            ui::explorer::find(&app.views, app.focused)
                .expect("the focused view")
                .selected_entries()
                .iter()
                .map(|e| e.name.clone())
                .collect()
        }

        #[test]
        fn an_address_naming_a_file_selects_it_in_its_folder() {
            let mut app = app_with("sftp://u@host/srv/a.txt");
            connected(&mut app);
            let target = Location::parse("sftp://u@host/srv/a.txt");
            let _ = app.handle_address_probed(app.address_seq, target, true);
            assert_eq!(here(&app), Location::parse("sftp://u@host/srv"));
            assert_eq!(selected_after_listing(&mut app, &["a.txt", "b"]), ["a.txt"]);
        }

        #[test]
        fn show_items_selects_the_item_once_connected() {
            let mut app = app();
            let event = skidbladnir::integration::dbus::Event::Reveal(Location::parse(
                "sftp://u@host/srv/b",
            ));
            let _ = app.handle_dbus_event(event);
            connected(&mut app);
            assert_eq!(here(&app), Location::parse("sftp://u@host/srv"));
            assert_eq!(selected_after_listing(&mut app, &["a", "b"]), ["b"]);
        }

        #[test]
        fn only_the_latest_address_is_opened() {
            let mut app = app_with("sftp://u@host/");
            connected(&mut app);
            browse(&mut app, "sftp://u@host/one");
            let first = app.address_seq;
            browse(&mut app, "sftp://u@host/two");
            let one = Location::parse("sftp://u@host/one");
            let _ = app.handle_address_probed(first, one, false);
            assert_eq!(here(&app), Location::parse("sftp://u@host/"));
            let two = Location::parse("sftp://u@host/two");
            let _ = app.handle_address_probed(app.address_seq, two.clone(), false);
            assert_eq!(here(&app), two);
        }
    }

    #[tokio::test]
    async fn only_a_file_or_a_link_to_one_is_shown_in_its_folder() {
        use skidbladnir::core::fs::entry::FileEntry;
        use skidbladnir::core::vfs::FakeBackend;
        let entry = |name: &str, kind, is_symlink| FileEntry {
            name: name.into(),
            kind,
            size: 0,
            modified: None,
            is_symlink,
            mode: None,
        };
        let backend = FakeBackend::new()
            .with_dir(
                "/d",
                vec![
                    entry("file", EntryKind::File, false),
                    entry("folder", EntryKind::Directory, false),
                    entry("to-folder", EntryKind::Other, true),
                    entry("to-file", EntryKind::Other, true),
                ],
            )
            .with_dir("/d/to-folder", Vec::new());
        for (name, expected) in [
            ("file", true),
            ("folder", false),
            ("to-folder", false),
            ("to-file", true),
            ("missing", false),
        ] {
            let location = Location::parse(&format!("sftp://host/d/{name}"));
            assert_eq!(names_a_file(&backend, &location).await, expected, "{name}");
        }
    }

    #[test]
    fn an_address_with_no_usable_server_never_connects() {
        for address in ["sftp:///srv", "sftp://ho st/", "sftp://u@host\nTrust me/"] {
            let mut app = app();
            browse(&mut app, address);
            assert!(app.pending_connect.is_none(), "{address}");
            assert_eq!(headlines(&app).len(), 1, "{address}");
        }
    }

    #[test]
    fn an_address_this_build_cannot_open_is_worded() {
        let scheme = if cfg!(feature = "sftp") {
            "smb"
        } else {
            "sftp"
        };
        let app = app_with(&format!("{scheme}://host/x"));
        assert!(app.pending_connect.is_none());
        assert!(here(&app).is_local());
        assert_eq!(
            headlines(&app),
            [format!(
                "Couldn't open “{scheme}://host/x”: this version can't open {scheme} addresses."
            )]
        );
    }
}
