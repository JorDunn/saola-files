//! The connect-to-server dialog (Stage 14): opening it, submitting a
//! `ConnectRequest`, its host-key/auth prompts, and the connect
//! attempt's event stream.

use std::ffi::OsStr;

use iced::Task;

use core::failure::{Cause, Failure, Operation};
use core::fs::entry::EntryKind;
use core::remote;
use core::vfs::{Backend, Location, VfsError, split_authority};
use skidbladnir::{config, core, modules, tr, ui};
use ui::display_name::{elide_middle, readable};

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
        let authority = location.authority.as_deref().unwrap_or_default();
        let (user, _, _) = split_authority(authority);
        // A name over the limits was refused, never connected to; its middle
        // may go, so both ends of it can still be read.
        let shown = |name: &str| elide_middle(&readable(OsStr::new(name)), SHOWN_UNITS);
        let mut failure = Failure::new(shown(host_and_port(authority)), cause);
        if let Some(user) = user {
            failure = failure.to(shown(user));
        }
        self.report_new(Operation::OpenAddress, vec![failure]);
    }

    /// Goes to an address whose server is connected. Browsing has to look
    /// first, because a file is shown in its folder.
    fn arrive(&mut self, location: Location, arrival: Arrival) -> Task<Message> {
        self.address_seq += 1;
        let seq = self.address_seq;
        self.trash_active = false;
        let named = location.path.file_name().is_some();
        // Where the person is now, to tell later whether they moved.
        let from = ui::explorer::find(&self.views, self.focused)
            .map_or_else(|| location.clone(), |view| view.location().clone());
        match arrival {
            Arrival::Open if named => Task::perform(is_file(location), move |(location, file)| {
                Message::AddressProbed(seq, from.clone(), location, file)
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

    /// `Message::AddressProbed`'s handling. Dropped silently when a later
    /// address has arrived. A person who has moved on since (gone elsewhere,
    /// to the Trash, or into a rename) is left alone and told why.
    pub(super) fn handle_address_probed(
        &mut self,
        seq: u64,
        from: Location,
        location: Location,
        is_file: bool,
    ) -> Task<Message> {
        if seq != self.address_seq {
            return Task::none();
        }
        let stayed = !self.trash_active
            && ui::explorer::find(&self.views, self.focused)
                .is_some_and(|view| *view.location() == from && view.rename_state().is_none());
        if !stayed {
            self.report_address(&location, tr!("address-moved-on").into());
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
        pending.connect.server = location.authority.as_deref().map(|authority| {
            let (user, _, _) = split_authority(authority);
            ui::dialogs::connect::Server {
                host: readable(OsStr::new(host_and_port(authority))),
                user: user.map(|user| readable(OsStr::new(user))),
            }
        });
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

/// The longest host name DNS allows.
const MAX_HOST_BYTES: usize = 253;

/// SSH sets no limit on a user name; this is twice what Linux accepts and
/// leaves room for the `name@domain` form hosting services use.
const MAX_USER_BYTES: usize = 64;

/// The most of an over-long, refused name a notice shows.
const SHOWN_UNITS: usize = 300;

/// The server part of an authority, as written: `host[:port]`.
fn host_and_port(authority: &str) -> &str {
    authority.rsplit('@').next().unwrap_or_default()
}

/// Whether the authority is one a person can read in a prompt and a server
/// can be found by: printable ASCII, with a host, neither name over its
/// limit.
fn names_a_server(location: &Location) -> bool {
    location.authority.as_deref().is_some_and(|authority| {
        let (user, host, _) = split_authority(authority);
        authority.chars().all(|c| c.is_ascii_graphic())
            && !host.is_empty()
            && !host.starts_with(':')
            && host.len() <= MAX_HOST_BYTES
            && user.is_none_or(|user| user.len() <= MAX_USER_BYTES)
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

    /// Every notice as its headline followed by its lines, newest first.
    fn notices(app: &App) -> Vec<Vec<String>> {
        app.error_notice
            .notices()
            .map(|notice| {
                let summary = notice.summary();
                std::iter::once(summary.headline.clone())
                    .chain(summary.details.iter().cloned())
                    .collect()
            })
            .collect()
    }

    /// The one-failure notice for an address.
    fn notice(server: &str, user: Option<&str>, reason: &str) -> Vec<String> {
        let mut lines = vec!["Couldn't open a server address.", "Server", server];
        if let Some(user) = user {
            lines.extend(["User", user]);
        }
        let reason = format!("Reason: {reason}.");
        lines.push(&reason);
        lines.into_iter().map(str::to_owned).collect()
    }

    fn browse(app: &mut App, address: &str) {
        let event = skidbladnir::integration::dbus::Event::Browse(Location::parse(address));
        let _ = app.handle_dbus_event(event);
    }

    #[cfg(feature = "sftp")]
    mod with_sftp {
        use std::sync::Arc;

        use super::super::super::MIN_WINDOW_SIZE;
        use super::super::super::test_support::Screen;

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
            assert!(notices(&app).is_empty());
        }

        #[test]
        fn a_password_in_the_address_is_nowhere_in_the_dialog() {
            let app = app_with("sftp://u:hunter2@host/srv");
            let dialog = app.pending_connect.as_ref().expect("a dialog");
            assert_eq!(dialog.connect.uri, "sftp://u@host/srv");
            let server = dialog.connect.server.as_ref().expect("a server");
            assert_eq!(server.host, "host");
            assert_eq!(server.user.as_deref(), Some("u"));
        }

        #[test]
        fn a_refused_address_is_reported_and_the_window_stays() {
            let mut app = app_with("sftp://u@host/srv");
            let before = here(&app);
            deliver(&mut app, refused());
            assert!(app.pending_connect.is_none());
            assert_eq!(here(&app), before);
            let reason = "host:22: the host key was not trusted";
            assert_eq!(notices(&app), [notice("host", Some("u"), reason)]);
        }

        #[test]
        fn a_cancelled_address_is_reported() {
            let mut app = app_with("sftp://u@host/srv");
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::CancelRequested);
            assert!(app.pending_connect.is_none());
            let reason = "the connection was cancelled";
            assert_eq!(notices(&app), [notice("host", Some("u"), reason)]);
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
            let reason = "close the connection window first, then try again";
            assert_eq!(notices(&app), [notice("second", Some("u"), reason)]);
            let _ = app.handle_connect_message(ui::dialogs::connect::Message::AuthSubmitted);
            assert_eq!(answer.try_recv().ok(), Some(Some("secret".to_owned())));
        }

        #[test]
        fn the_same_address_again_is_not_a_failure() {
            let mut app = app_with("sftp://u@host/srv");
            let attempt = pending(&app);
            browse(&mut app, "sftp://u@host/srv");
            assert_eq!(pending(&app), attempt);
            assert!(notices(&app).is_empty());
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
            let _ = app.handle_address_probed(app.address_seq, here(&app), target, true);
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
        fn a_late_answer_leaves_a_person_who_moved_on_alone() {
            let mut app = app_with("sftp://u@host/");
            connected(&mut app);
            browse(&mut app, "sftp://u@host/srv/a");
            let from = here(&app);
            let _ = app.navigate_active(Location::parse("sftp://u@host/elsewhere"));
            let target = Location::parse("sftp://u@host/srv/a");
            let _ = app.handle_address_probed(app.address_seq, from, target, false);
            assert_eq!(here(&app), Location::parse("sftp://u@host/elsewhere"));
            let reason = "you moved on before the server answered";
            assert_eq!(notices(&app), [notice("host", Some("u"), reason)]);
        }

        #[test]
        fn a_late_answer_does_not_drop_a_rename() {
            let mut app = app_with("sftp://u@host/");
            connected(&mut app);
            let _ = selected_after_listing(&mut app, &["a"]);
            let from = here(&app);
            browse(&mut app, "sftp://u@host/srv");
            for message in [
                ui::dirview::Message::RowClicked(0),
                ui::dirview::Message::Action(skidbladnir::keymap::Action::Rename),
            ] {
                let _ = app.update_view(app.focused, message);
            }
            let renaming = |app: &App| {
                ui::explorer::find(&app.views, app.focused)
                    .is_some_and(|view| view.rename_state().is_some())
            };
            assert!(renaming(&app), "the setup opens a rename");
            let target = Location::parse("sftp://u@host/srv");
            let _ = app.handle_address_probed(app.address_seq, from.clone(), target, false);
            assert!(renaming(&app));
            assert_eq!(here(&app), from);
        }

        const SIZES: [(f32, f32); 4] = [
            (MIN_WINDOW_SIZE.width, MIN_WINDOW_SIZE.height),
            (500.0, 400.0),
            (900.0, 600.0),
            (1100.0, 720.0),
        ];

        /// A host of the longest allowed length, its real domain last.
        fn long_host() -> String {
            let mut host = "good.example.com.".repeat(15);
            host.truncate(253 - ".evil.example".len());
            host + ".evil.example"
        }

        fn long_address() -> String {
            let user = "admin.intranet.example.com.".repeat(3);
            format!("sftp://{}@{}/", &user[..64], long_host())
        }

        /// Asserts that `text` is drawn whole inside the window: all of its
        /// lines, wrapped by character to the width it was given.
        fn assert_whole(screen: &mut Screen, text: &str, what: &str) {
            let (bounds, visible) = screen
                .find_bounds(text)
                .unwrap_or_else(|| panic!("{what}: not drawn"));
            let needed = screen.mono_size(text, bounds.width);
            assert!(
                needed.width <= bounds.width + 0.5 && needed.height <= bounds.height + 0.5,
                "{what}: needs {needed:?}, has {bounds:?}"
            );
            assert!(
                visible.is_some_and(
                    |v| v.width + 0.5 >= bounds.width && v.height + 0.5 >= bounds.height
                ),
                "{what}: {bounds:?} shows only {visible:?}"
            );
        }

        fn prompts() -> [(&'static str, remote::ConnectEvent); 3] {
            let (answer, _) = futures::channel::mpsc::channel(1);
            let (trust, _) = futures::channel::mpsc::channel(1);
            let password = remote::AuthStage::Password { user: "u".into() };
            let passphrase = remote::AuthStage::KeyPassphrase {
                key_path: "/home/u/.ssh/id_ed25519".into(),
            };
            [
                (
                    "password",
                    remote::ConnectEvent::AuthPrompt {
                        stage: password,
                        reply: answer.clone(),
                    },
                ),
                (
                    "passphrase",
                    remote::ConnectEvent::AuthPrompt {
                        stage: passphrase,
                        reply: answer,
                    },
                ),
                (
                    "host key",
                    remote::ConnectEvent::HostKeyPrompt {
                        prompt: remote::HostKeyPrompt {
                            host: long_host(),
                            port: 22,
                            key_type: "ssh-ed25519".into(),
                            fingerprint: "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
                                .into(),
                        },
                        reply: trust,
                    },
                ),
            ]
        }

        #[test]
        fn every_prompt_shows_the_whole_host_at_any_window_size() {
            for (width, height) in SIZES {
                for (name, event) in prompts() {
                    let mut app = app_with(&long_address());
                    deliver(&mut app, event);
                    let mut screen = Screen::new(app, width, height);
                    let what = format!("{name} prompt at {width}x{height}");
                    assert_whole(&mut screen, &long_host(), &what);
                    assert!(screen.find("Server").is_some(), "{what}: no label");
                }
            }
        }

        #[test]
        fn a_notice_shows_the_whole_host_at_any_window_size() {
            for (width, height) in SIZES {
                let mut app = app_with(&long_address());
                deliver(&mut app, refused());
                let mut screen = Screen::new(app, width, height);
                let what = format!("notice at {width}x{height}");
                assert_whole(&mut screen, &long_host(), &what);
            }
        }

        #[test]
        fn a_newer_address_notice_shows_its_host_above_older_notices() {
            let (width, height) = SIZES[0];
            let mut app = app_with(&long_address());
            for operation in [Operation::Copy, Operation::Move, Operation::Trash] {
                let cause = Cause::from("older".to_owned());
                app.report_new(operation, vec![Failure::new("f", cause)]);
            }
            deliver(&mut app, refused());
            let mut screen = Screen::new(app, width, height);
            assert_whole(&mut screen, &long_host(), "notice over three others");
        }

        #[test]
        fn a_name_that_could_disguise_the_server_is_made_visible() {
            let mut app = app();
            let _ = app.open_connect_dialog(Some("sftp://u@a\u{202E}b/".into()), true);
            let server = app
                .pending_connect
                .as_ref()
                .and_then(|p| p.connect.server.as_ref());
            assert_eq!(server.expect("a server").host, "a\u{FFFD}b");
        }

        #[test]
        fn an_outside_address_with_an_overlong_name_never_connects() {
            let long_user = "u".repeat(65);
            let too_long = format!("x{}", long_host());
            for address in [
                format!("sftp://{long_user}@host/"),
                format!("sftp://{too_long}/"),
                format!("sftp://{too_long}:22/"),
                format!("sftp://host:{too_long}/"),
            ] {
                let mut app = app();
                browse(&mut app, &address);
                assert!(app.pending_connect.is_none(), "{address}");
                assert_eq!(notices(&app).len(), 1, "{address}");
            }
            let mut app = app();
            browse(
                &mut app,
                &format!("sftp://{}@{}:65535/", "u".repeat(64), long_host()),
            );
            assert!(
                app.pending_connect.is_some(),
                "the limits themselves are allowed"
            );
        }

        #[test]
        fn only_the_latest_address_is_opened() {
            let mut app = app_with("sftp://u@host/");
            connected(&mut app);
            browse(&mut app, "sftp://u@host/one");
            let first = app.address_seq;
            browse(&mut app, "sftp://u@host/two");
            let one = Location::parse("sftp://u@host/one");
            let _ = app.handle_address_probed(first, here(&app), one, false);
            assert_eq!(here(&app), Location::parse("sftp://u@host/"));
            let two = Location::parse("sftp://u@host/two");
            let _ = app.handle_address_probed(app.address_seq, here(&app), two.clone(), false);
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
            assert_eq!(notices(&app).len(), 1, "{address}");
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
        let reason = format!("this version can't open {scheme} addresses");
        assert_eq!(notices(&app), [notice("host", None, &reason)]);
    }
}
