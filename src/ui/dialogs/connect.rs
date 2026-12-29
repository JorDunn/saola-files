//! The connect dialog (Stage 14): a URI entry plus the saved `[[server]]`
//! list from the config, and — once a connect attempt is under way — the
//! same dialog surface swaps its body for whatever `core::remote::
//! RemoteManager`'s handshake is waiting on (a host-key confirmation, a
//! passphrase/password prompt, or a plain "Connecting…" status), and
//! finally a worded failure if it doesn't work out. Built on the Stage 12
//! dialog kit exactly like `ui::dialogs::conflict`/`properties` — see
//! either's doc comment for the shared conventions (`style::dialog::
//! surface`, the modal scrim, `sizes.dialog_width`) this one repeats
//! rather than re-derives.
//!
//! **Where the state lives.** `main.rs::App`'s `PendingConnect` owns the
//! actual `core::remote::ConnectRequest`/its event subscription and the
//! two prompt reply `mpsc::Sender`s (`host_key_reply`/`auth_reply`) — the
//! same "App owns the plumbing, this module only ever renders a pure
//! snapshot" split `ui::dialogs::properties::Properties`/`PendingProperties`
//! already draws. [`Connect`] is that snapshot; [`Phase`] is which of the
//! handshake's stages it's currently showing.
//!
//! **Reused, not reinvented.** [`Phase::HostKey`] carries `core::remote::
//! HostKeyPrompt` and [`Phase::Auth`] carries `core::remote::AuthStage`
//! directly rather than this module defining its own parallel copies —
//! one type per concept, per CLAUDE.md's simplification instincts.

use std::ffi::OsStr;

use iced::keyboard::key::Named;
use iced::widget::text::Wrapping;
use iced::widget::{Space, button, column, container, row, scrollable, text, text_input};
use iced::{Center, Element, Fill, Length, Subscription};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style, widget};

use crate::config::SavedServer;
use crate::core::remote::{AuthStage, ConnectEvent, ConnectRequest, HostKeyPrompt};
use crate::ui::card_input;
use crate::ui::display_name::{readable, readable_words};
use crate::{tr, tr_static};

/// The saved-servers list's fixed height — layout-specific to this
/// dialog's own body, not a midgard design-system size (same
/// distinction `ui::dialogs::properties::LABEL_COLUMN` draws for its own
/// local layout constant).
const SERVER_LIST_HEIGHT: f32 = 160.0;

/// The dialog's card, which Tab stays inside (`ui::focus_cycle`). Every
/// control in it takes the focus in the order it is drawn, and the first is
/// where the focus starts: the field, or "Don't Trust" for a host key.
pub const CARD_ID: &str = "connect-dialog";

#[derive(Debug, Clone)]
pub enum Message {
    /// The URI field's live buffer, while [`Phase::Entering`].
    UriChanged(String),
    /// A saved server row was clicked — fills the URI field with it
    /// rather than submitting immediately, so the human can review/edit
    /// before connecting (e.g. a saved server whose `uri` has no
    /// `user@` and needs one typed in for a different account).
    ServerPicked(String),
    /// The URI field's Enter key, or the dialog's "Connect" button.
    ConnectRequested,
    /// The footer's "Cancel" button, or a click on the modal scrim —
    /// closes the dialog outright. While a connect attempt is in flight
    /// (any phase past [`Phase::Entering`]), `main.rs::App` also cancels
    /// the underlying `ConnectRequest` — see that phase's own reasoning
    /// for why this dialog's scrim behaves like `properties`'s (a sane
    /// dismiss default exists: "never mind, stop trying"), not
    /// `conflict`'s (which swallows the click because there's no sane
    /// default to fall back to).
    CancelRequested,
    /// The host-key confirmation's Trust/Don't Trust buttons.
    HostKeyDecided(bool),
    /// The passphrase/password field's live buffer, while [`Phase::Auth`].
    AuthInputChanged(String),
    /// The passphrase/password field's Enter key, or its "Submit" button.
    AuthSubmitted,
    /// "Skip this key" (only shown for [`AuthStage::KeyPassphrase`]) —
    /// answers the prompt with `None`, which `modules::sftp::try_key_file`
    /// reads as "move on to the next candidate" rather than a hard
    /// failure.
    AuthSkipped,
    /// The pointer went down somewhere while a host key is asked about.
    PressedAtHostKey,
}

/// Which stage of the handshake the dialog is currently showing.
pub enum Phase {
    /// The URI field + saved-servers picker — the dialog's opening state
    /// whenever it wasn't opened by clicking an already-known sidebar
    /// server row (see `main.rs::App::navigate_active`'s auto-connect
    /// path, which skips straight to [`Phase::Connecting`]).
    Entering,
    /// A connect attempt is running and hasn't hit a prompt yet (still
    /// doing TCP/key-exchange, or an authentication method that doesn't
    /// need a human — ssh-agent, an unencrypted default key).
    Connecting,
    /// `core::remote::ConnectEvent::HostKeyPrompt` landed — first contact
    /// with this host, waiting on Trust/Don't Trust.
    HostKey(HostKeyPrompt),
    /// `core::remote::ConnectEvent::AuthPrompt` landed — waiting on a
    /// passphrase or password. The `String` is the field's live input
    /// buffer (this module's one piece of genuinely-local state, the same
    /// way `ui::dirview::rename`'s edit buffer lives beside the state it
    /// edits rather than back on `App`).
    Auth(AuthStage, String),
    /// The attempt ended in `core::remote::ConnectEvent::Failed` — the
    /// error's own `Display` wording stays on screen with a "Close"
    /// button rather than the dialog vanishing the instant it fails
    /// (CLAUDE.md's capability-honest posture: a failure is worded, not
    /// hidden). Retrying means reopening the dialog from the sidebar —
    /// there's no "back to `Phase::Entering` with the same URI" step this
    /// stage wires up; a future stage could add one without touching
    /// anything outside this `match` arm and `Self::status_body`'s call
    /// site for it.
    Failed(String),
}

/// The server an attempt is talking to, ready to draw.
pub struct Server {
    pub host: String,
    /// `None` for a scheme with no port of its own and none written.
    pub port: Option<u16>,
    pub user: Option<String>,
}

/// The dialog's render-time snapshot. See the module doc comment for the
/// App/dialog state split.
pub struct Connect {
    pub uri: String,
    /// `scheme://[user@]host[:port]` of the attempt under way, shown beside
    /// every prompt so it is clear which server is asking.
    pub server: Option<Server>,
    pub servers: Vec<SavedServer>,
    pub phase: Phase,
}

impl Connect {
    pub fn new(uri: String, servers: Vec<SavedServer>) -> Self {
        Connect {
            uri,
            server: None,
            servers,
            phase: Phase::Entering,
        }
    }
}

/// Bridges `core::remote::connect`'s plain `BoxStream` into an
/// `iced::Subscription`, identified by `request` (its manual `Hash`-by-
/// `id` — see that type's doc comment) — the exact same shape `ui::
/// dialogs::progress::subscription`/`properties::subscription` already
/// draw over `ops::run`/`size::run`, just keyed by a `ConnectRequest`.
pub fn subscription(request: &ConnectRequest) -> Subscription<ConnectEvent> {
    Subscription::run_with(request.clone(), crate::core::remote::connect)
}

pub fn view<'a>(t: &'a Theme, connect: &'a Connect) -> Element<'a, Message> {
    let title = || {
        text(tr!("connect-title"))
            .size(t.typography.roles.dialog_title.size)
            .font(convert::display_font(t))
            .color(t.ground(Chrome::Window).text.primary.into_iced())
    };

    let body: Element<'a, Message> = match &connect.phase {
        Phase::Entering => entering_body(t, connect),
        Phase::Connecting => status_body(t, Icon::Globe, tr_static!("connect-connecting"), None),
        Phase::HostKey(prompt) => host_key_body(t, prompt),
        Phase::Auth(stage, input) => auth_body(t, stage, input),
        Phase::Failed(message) => status_body(
            t,
            Icon::X,
            message,
            Some(cancel_row(t, tr_static!("action-close"))),
        ),
    };

    // Past the URI field the server takes the title's place: it is the first
    // thing in the dialog, so it stays on screen when the window is small.
    let server = match &connect.phase {
        Phase::Entering => None,
        _ => connect.server.as_ref(),
    };
    let heading: Element<'a, Message> = match server {
        Some(server) => {
            // The user being signed in, which a default may have filled in.
            let user = match &connect.phase {
                Phase::Auth(AuthStage::Password { user }, _) => Some(readable(OsStr::new(user))),
                _ => server.user.clone(),
            };
            server_block(t, server, user)
        }
        None => title().into(),
    };

    let content = column![heading, body]
        .spacing(t.sizes.popover_padding / 2.0)
        .width(Length::Fixed(t.sizes.dialog_width));

    // Scrolls when the window is too short for it, so the buttons stay
    // reachable under a long server name.
    let content = scrollable(container(content).padding(t.sizes.popover_padding))
        .style(style::scrollable::rest(t, Chrome::Window))
        .height(Length::Shrink);
    let content = widget::keep_focus_in_view(content);

    // Same card `ui::dialogs::conflict::view`/`properties::view` use.
    let card = container(content)
        .id(CARD_ID)
        .style(style::dialog::surface(t, Chrome::Window));
    // Trusting a key takes a click or a Tab to it, so a press that only
    // moved the focus to the button is undone.
    let on_press = matches!(connect.phase, Phase::HostKey(_)).then_some(Message::PressedAtHostKey);
    card_input::card(card, on_press)
}

/// Which server is asking: the host on lines of its own, wrapped by
/// character so it is never cut, then the port on its own line, then the user.
fn server_block<'a>(
    t: &'a Theme,
    server: &'a Server,
    user: Option<String>,
) -> Element<'a, Message> {
    let label = |words: String| {
        text(words)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font(t))
            .color(t.ground(Chrome::Window).text.secondary.into_iced())
    };
    let name = |words: String| {
        text(words)
            .size(t.typography.roles.secondary.size)
            .font(convert::mono_font(t))
            .color(t.ground(Chrome::Window).text.primary.into_iced())
            .wrapping(Wrapping::Glyph)
            .width(Fill)
    };

    let mut block = column![
        label(tr!("connect-server-label")),
        name(server.host.clone())
    ];
    if let Some(port) = server.port {
        // As text: a number would be grouped ("2,222").
        block = block.push(label(tr!("connect-port", port = port.to_string())));
    }
    if let Some(user) = user {
        block = block
            .push(label(tr!("connect-user-label")))
            .push(name(user));
    }
    block.into()
}

fn entering_body<'a>(t: &'a Theme, connect: &'a Connect) -> Element<'a, Message> {
    let field = text_input(tr_static!("connect-uri-placeholder"), &connect.uri)
        .on_input(Message::UriChanged)
        .on_submit(Message::ConnectRequested)
        .style(style::text_input::rest(t, Chrome::Window))
        .font(convert::mono_font(t))
        .size(t.typography.roles.secondary.size)
        .width(Fill);

    let mut rows: Vec<Element<'a, Message>> = Vec::new();
    if connect.servers.is_empty() {
        rows.push(
            text(tr!("connect-no-saved-servers"))
                .size(t.typography.roles.secondary.size)
                .font(convert::ui_font_regular(t))
                .color(t.ground(Chrome::Window).text.secondary.into_iced())
                .into(),
        );
    } else {
        rows.push(widget::section_label(
            t,
            Chrome::Window,
            tr_static!("connect-saved-servers"),
        ));
        rows.extend(connect.servers.iter().map(|server| server_row(t, server)));
    }

    let saved = container(
        scrollable(column(rows).width(Fill))
            .style(style::scrollable::rest(t, Chrome::Window))
            .width(Fill)
            .height(Length::Fixed(SERVER_LIST_HEIGHT)),
    )
    .style(style::container::inset(t, Chrome::Window))
    .padding(t.sizes.gap_tight);

    let connect_button = button(
        row![
            icon::icon(
                t,
                Icon::Globe,
                t.sizes.icon_row,
                t.ground(Chrome::Window).interaction.on_active.into_iced(),
            ),
            text(tr!("connect-connect"))
                .size(t.typography.roles.body.size)
                .font(convert::ui_font(t)),
        ]
        .spacing(t.sizes.pill_gap)
        .align_y(Center),
    )
    .style(style::button::emphasis(t, Chrome::Window, true))
    .padding(PADDINGS.dialog_button)
    .on_press(Message::ConnectRequested);
    let connect_button = stop(t, connect_button, Message::ConnectRequested);

    let footer = widget::footer_strip(
        t,
        Chrome::Window,
        row![cancel_button(t), Space::new().width(Fill), connect_button]
            .width(Fill)
            .align_y(Center),
    );

    column![field, saved, footer]
        .spacing(t.sizes.gap_tight)
        .into()
}

fn server_row<'a>(t: &'a Theme, server: &'a SavedServer) -> Element<'a, Message> {
    let content = row![
        icon::icon(
            t,
            Icon::Server,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        column![
            text(readable_words(&server.name))
                .size(t.typography.roles.body.size)
                .font(convert::ui_font(t)),
            text(readable_words(&server.uri))
                .size(t.typography.roles.secondary.size)
                .font(convert::mono_font(t))
                .color(t.ground(Chrome::Window).text.secondary.into_iced()),
        ]
        .spacing(0.0),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center)
    .height(Fill);

    let picked = Message::ServerPicked(server.uri.clone());
    let row = button(content)
        .style(style::button::list_row(t, Chrome::Window, false, false))
        .width(Fill)
        .height(t.sizes.list_row)
        .padding([0.0, t.sizes.pill_gap])
        .on_press(picked.clone());
    stop(t, row, picked)
}

/// A button as a stop of the Tab key, pressed by Enter or Space, with the
/// theme's focus ring.
fn stop<'a>(
    t: &'a Theme,
    button: impl Into<Element<'a, Message>>,
    on_press: Message,
) -> Element<'a, Message> {
    widget::focus_stop(t, Chrome::Window, button, move |key| {
        matches!(key, Named::Enter | Named::Space).then(|| on_press.clone())
    })
}

/// A one-line icon + message body, optionally followed by a footer row —
/// shared by the "Connecting…" and "Failed" phases, which are both just
/// "one glyph, one line of text" with a different (or absent) footer.
fn status_body<'a>(
    t: &'a Theme,
    glyph: Icon,
    message: &'a str,
    footer: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let line = row![
        icon::icon(
            t,
            glyph,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        text(readable_words(message))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font_regular(t))
            .color(t.ground(Chrome::Window).text.primary.into_iced()),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center);

    match footer {
        Some(footer) => column![line, footer].spacing(t.sizes.gap_tight).into(),
        None => line.into(),
    }
}

fn host_key_body<'a>(t: &'a Theme, prompt: &'a HostKeyPrompt) -> Element<'a, Message> {
    let title = row![
        icon::icon(
            t,
            Icon::Lock,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        text(tr!("connect-host-key-heading"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center);

    let detail = text(tr!(
        "connect-host-key-detail",
        key_type = prompt.key_type.as_str(),
        fingerprint = prompt.fingerprint.as_str()
    ))
    .size(t.typography.roles.secondary.size)
    .font(convert::mono_font(t))
    .color(t.ground(Chrome::Window).text.secondary.into_iced());

    let trust = button(
        text(tr!("connect-trust"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::emphasis(t, Chrome::Window, true))
    .padding(PADDINGS.dialog_button)
    .on_press(Message::HostKeyDecided(true));
    let trust = stop(t, trust, Message::HostKeyDecided(true));

    let footer = widget::footer_strip(
        t,
        Chrome::Window,
        row![
            cancel_labeled_button(
                t,
                tr_static!("connect-dont-trust"),
                Message::HostKeyDecided(false)
            ),
            Space::new().width(Fill),
            trust
        ]
        .width(Fill)
        .align_y(Center),
    );

    column![title, detail, footer]
        .spacing(t.sizes.gap_tight)
        .into()
}

fn auth_body<'a>(t: &'a Theme, stage: &'a AuthStage, input: &'a str) -> Element<'a, Message> {
    let (label, placeholder) = match stage {
        AuthStage::KeyPassphrase { key_path } => (
            tr!(
                "connect-passphrase-for",
                path = readable(key_path.as_os_str())
            ),
            tr_static!("connect-passphrase-placeholder"),
        ),
        AuthStage::Password { .. } => (
            tr!("connect-password-heading"),
            tr_static!("connect-password-placeholder"),
        ),
    };

    let title = row![
        icon::icon(
            t,
            Icon::Lock,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        text(label)
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t))
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center);

    let field = text_input(placeholder, input)
        .on_input(Message::AuthInputChanged)
        .on_submit(Message::AuthSubmitted)
        .secure(true)
        .style(style::text_input::rest(t, Chrome::Window))
        .font(convert::ui_font_regular(t))
        .size(t.typography.roles.secondary.size)
        .width(Fill);

    let submit = button(
        text(tr!("connect-submit"))
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::emphasis(t, Chrome::Window, true))
    .padding(PADDINGS.dialog_button)
    .on_press(Message::AuthSubmitted);
    let submit = stop(t, submit, Message::AuthSubmitted);

    // "Skip this key" only makes sense for a key passphrase (there's a
    // next candidate — another default key file, or password auth — to
    // fall through to); a skipped password prompt has nothing left to try
    // and is exactly what "Cancel" already means.
    let secondary: Element<'a, Message> = match stage {
        AuthStage::KeyPassphrase { .. } => {
            cancel_labeled_button(t, tr_static!("connect-skip-key"), Message::AuthSkipped)
        }
        AuthStage::Password { .. } => cancel_button(t),
    };

    let footer = widget::footer_strip(
        t,
        Chrome::Window,
        row![secondary, Space::new().width(Fill), submit]
            .width(Fill)
            .align_y(Center),
    );

    column![title, field, footer]
        .spacing(t.sizes.gap_tight)
        .into()
}

fn cancel_button<'a>(t: &'a Theme) -> Element<'a, Message> {
    cancel_labeled_button(t, tr_static!("action-cancel"), Message::CancelRequested)
}

fn cancel_row<'a>(t: &'a Theme, label: &'a str) -> Element<'a, Message> {
    row![
        Space::new().width(Fill),
        cancel_labeled_button(t, label, Message::CancelRequested)
    ]
    .width(Fill)
    .into()
}

fn cancel_labeled_button<'a>(
    t: &'a Theme,
    label: &'a str,
    on_press: Message,
) -> Element<'a, Message> {
    let button = button(
        text(label)
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::rest(t, Chrome::Window))
    .padding(PADDINGS.dialog_button)
    .on_press(on_press.clone());
    stop(t, button, on_press)
}
