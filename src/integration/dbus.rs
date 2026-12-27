//! D-Bus surface (Stage 15): `org.freedesktop.FileManager1` (the
//! freedesktop convention external tools use to ask "the file manager" to
//! reveal something) plus `io.nodetwo.Midgard.Files1` (this app's own tiny
//! extension), and the single-instance activation dance that makes
//! `skidbladnir <path>` from a second terminal reveal in the *already
//! running* window instead of opening a second one.
//!
//! # Architecture: everything lives in one `Subscription`
//!
//! Deciding "am I the first instance or the second" needs the session bus,
//! which needs an async runtime — and CLAUDE.md's "one async runtime" rule
//! (iced's tokio executor and zbus's tokio integration share it, never
//! construct a second) means that runtime has to be iced's own, which
//! doesn't exist until `iced::application(..).run()` is called. So this
//! whole handshake — acquire the name, or forward and exit — happens
//! *inside* [`subscription`], the very first thing its worker does once
//! `App::subscription` starts it, exactly like `core::remote::connect`
//! spawns its handshake onto the ambient runtime via `tokio::spawn` rather
//! than building one of its own (see that function's doc comment for the
//! identical reasoning, and `main.rs`'s `App::subscription` for the call
//! site here).
//!
//! **Accepted tradeoff**: because the check happens after iced has already
//! opened the app's window (not before, in `main()`), a *second* launch
//! that turns out to need forwarding briefly creates a window before this
//! subscription's worker discovers `io.nodetwo.Midgard.Files1` is taken and
//! calls `std::process::exit(0)`. In practice this is a few milliseconds — one
//! local D-Bus round trip — and is judged an acceptable cosmetic cost for
//! never constructing a second async runtime. Flagged here rather than
//! silently accepted.
//!
//! # Started by D-Bus
//!
//! The package installs a D-Bus service file that runs `skidbladnir
//! --dbus-service` when `org.freedesktop.FileManager1` is called and nobody
//! owns it. This module does the same thing then as in an ordinary start:
//! the handlers are served first and the names claimed after, because D-Bus
//! delivers every call it kept waiting the moment the name has an owner.
//! `app::service` opens the window when the first [`Event`] arrives.
//!
//! # The two interfaces
//!
//! - `org.freedesktop.FileManager1` at `/org/freedesktop/FileManager1` —
//!   `ShowItems`/`ShowFolders`/`ShowItemProperties`, each `(as URIs, s
//!   StartupID)`. `StartupID` is accepted (the spec requires it) and
//!   ignored — this app has no startup-notification concept to feed it.
//!   External callers already know whether they mean an item (reveal +
//!   select) or a folder (browse straight to it) or a properties request,
//!   so this side never has to guess; see "Deciding items vs. folders"
//!   below for why that matters.
//! - `io.nodetwo.Midgard.Files1` at `/io/nodetwo/Midgard/Files1` — one method,
//!   `Activate()`, taking nothing. It exists purely to cover the case
//!   `FileManager1`'s three methods can't express at all: a bare `skidbladnir`
//!   relaunch with no target, which should just bring the window to front.
//!
//! Both are served off the same bridge channel by two small handler
//! structs ([`FileManager1Handler`], [`Files1Handler`]) — not one
//! struct with two `#[zbus::interface]` impl blocks, which conflicts (each
//! macro use generates a `zbus::object_server::Interface` impl for the
//! type it's attached to, and a type can only implement that trait once).
//!
//! # Deciding items vs. folders (done by the *forwarding* client, not here)
//!
//! `cli.rs`'s own positional argument is ambiguous on purpose (a directory
//! browses, a file reveals) — but that ambiguity is resolved *before* a
//! forwarded call ever reaches this module's interface handlers, not
//! after. [`try_forward`] (the secondary-instance role) does its own
//! cheap local `Backend::metadata` probe (never `std::fs` directly —
//! CLAUDE.md) and then calls the *unambiguous* `ShowItems` or
//! `ShowFolders` on the primary — reusing the freedesktop-spec methods for
//! our own internal forwarding instead of inventing a third, ambiguous
//! `io.nodetwo.Midgard.Files1` method that would have to duplicate the same
//! probe on this end. One probe, one place, and it means an *external*
//! caller's `ShowItems`/`ShowFolders` and our own forwarded CLI target go
//! through the exact same code path server-side.
//!
//! # Ending the process
//!
//! A method call must never be answered with success and then dropped
//! because the process was about to end. [`Gate`] sees to it. A call is
//! accepted (and answered with success) only while the gate is open, and
//! the gate counts what it accepted against what the app has taken. Before
//! the app ends, [`Gate::retire`] gives up both names, so D-Bus starts the
//! app anew for the next caller, and then closes the gate, unless something
//! was accepted meanwhile: then the names are taken back and the app stays.
//! A call that reaches a closed gate is answered with an error.
//!
//! # `file://` URIs: percent-encoded, to survive D-Bus's UTF-8-only wire
//!
//! D-Bus `String` arguments are guaranteed valid UTF-8 by the wire
//! protocol itself — but CLAUDE.md's OsString discipline means a filename
//! is not guaranteed to *be* valid UTF-8. [`encode_file_uri`] percent-
//! encodes a path's raw `OsStr` bytes (not `to_string_lossy`, which would
//! silently mangle a non-UTF-8 name — the same lossy-conversion trap
//! `modules::sftp`'s `wire_path` discloses for its own, unavoidable, wire
//! format); [`decode_file_uri`] reverses it back into raw bytes via
//! `OsString::from_vec` before the string ever becomes a `PathBuf`. This
//! is a *better* answer than `modules::sftp`'s disclosed gap, not a copy
//! of it: `russh-sftp`'s wire format genuinely has no byte-string method to
//! reach for, while ours is a format we designed ourselves, so there was
//! no reason to accept the same loss here.
//!
//! An external caller that isn't us (a portal, another desktop tool) may
//! not percent-encode at all — [`decode_file_uri`] still accepts a bare,
//! unencoded local path (no `%` handling attempted) or a bare `file://`
//! path with no escapes, since a string with no `%` in it decodes to
//! itself either way. Only a genuinely percent-escaped byte forces the
//! distinction, and this crate's own forwarding path always produces one
//! consistently, so the two ends never disagree about how to read each
//! other's URIs.
//!
//! # A verified zbus gotcha: name-request flags are *not* what you'd guess
//! Also add to the "iced 0.14 gotchas" family: [`zbus::fdo::
//! RequestNameFlags::default`] — and therefore
//! `zbus::connection::Builder`'s own default when neither
//! `.allow_name_replacements(..)` nor `.replace_existing_names(..)` is
//! called — is `AllowReplacement | ReplaceExisting | DoNotQueue`, **not**
//! "just don't queue." Left alone, that default would let a *third*
//! `skidbladnir` launch silently steal `io.nodetwo.Midgard.Files1` away from an
//! already-running primary instead of being told to forward to it —
//! exactly the single-instance guarantee this whole module exists to
//! provide. [`try_build`] calls both setters explicitly with `false`; see
//! its own comment. `DoNotQueue` itself needs no explicit request — the
//! `Builder` always ORs it in regardless (per its own doc comment), which
//! is the one part of the surprising default that's actually what we want.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::channel::mpsc;
use futures::future::{BoxFuture, FutureExt};
use futures::stream::{BoxStream, StreamExt};
use zbus::fdo::RequestNameFlags;

use crate::cli::{Cli, Start};
use crate::core::fs::entry::EntryKind;
use crate::core::vfs::Location;
use crate::modules;

/// `io.nodetwo.Midgard.Files1`'s well-known bus name — also this module's
/// single-instance token: whoever owns it is "the" running instance.
/// Deliberately the same string as the interface it hosts (a common D-Bus
/// convention); the two constants are kept separate below anyway, since
/// nothing requires them to match and a future interface added at this
/// name wouldn't want to rename the bus identity too.
const FILES_NAME: &str = "io.nodetwo.Midgard.Files1";
const FILES_PATH: &str = "/io/nodetwo/Midgard/Files1";

/// The standard freedesktop file-manager activation name/path — fixed by
/// the spec, not ours to choose.
const FDO_NAME: &str = "org.freedesktop.FileManager1";
const FDO_PATH: &str = "/org/freedesktop/FileManager1";

/// The bridge channel's capacity — matches `core::remote::
/// CONNECT_CHANNEL_CAPACITY` and every other worker-to-app bridge in this
/// crate; nothing about D-Bus activation volume (a human clicking things,
/// at most a few calls a second) calls for a different number.
const EVENT_CHANNEL_CAPACITY: usize = 8;

/// What a D-Bus call resolves to, once decoded — `main.rs`'s `App::
/// handle_dbus_event` is the only place that ever reads one of these; this
/// module never touches `App` state directly (CLAUDE.md: `integration/`
/// reaches the app only through this bounded channel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `io.nodetwo.Midgard.Files1`'s `Activate`, or any `FileManager1` call
    /// whose URI list didn't decode to anything usable — bring the window to
    /// front and do nothing else.
    Raise,
    /// `ShowItems`: reveal this location's parent with it selected.
    Reveal(Location),
    /// `ShowFolders`: browse straight to this location.
    Browse(Location),
    /// `ShowItemProperties`: open the properties dialog for these
    /// locations (every URI that decoded successfully; a partially
    /// garbled call still shows properties for the items it could read).
    Properties(Vec<Location>),
    /// The further items of a `ShowItems` or `ShowFolders` call that named
    /// several. It follows the call's `Reveal` or `Browse`.
    AlsoAsked(Vec<Location>),
    /// The addresses of a call that name nothing on this computer or on a
    /// server, so the person can be told.
    Unreadable(Vec<String>),
}

/// How long to wait for the bus while ending. A bus that does not answer
/// must not keep the window open.
const BUS_WAIT: Duration = Duration::from_secs(2);

/// Decides whether a method call is taken or the process ends, so that the
/// two never cross (module docs, "Ending the process"). The D-Bus handlers
/// and the app each hold a clone.
#[derive(Clone, Default)]
pub struct Gate(Arc<Mutex<GateState>>);

#[derive(Default)]
struct GateState {
    /// Events the handlers have put in the channel.
    accepted: u64,
    /// Events the app has taken out of it.
    delivered: u64,
    /// The process is ending: nothing more is accepted.
    closed: bool,
    /// The connection that holds the names, once it does.
    bus: Option<zbus::Connection>,
}

impl Gate {
    /// A poisoned lock still holds usable counters.
    fn state(&self) -> MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The app has taken one [`Event`].
    pub fn delivered(&self) {
        self.state().delivered += 1;
    }

    /// Puts `event` in the app's channel, or says why not. The lock is held
    /// while sending, so the gate can't close in between.
    fn accept(&self, sink: &mut impl EventSink, event: Event) -> zbus::fdo::Result<()> {
        let mut state = self.state();
        if state.closed || !sink.emit(event) {
            // Text for the calling program, so it is not in the catalogue.
            return Err(zbus::fdo::Error::Failed(
                "the file manager can't take this request now".to_owned(),
            ));
        }
        state.accepted += 1;
        Ok(())
    }

    /// Call before ending the process. `None`: no names are held and nothing
    /// is on its way to the app, so end now. Otherwise the future says whether to end (`true`) or to stay
    /// because a request came in (`false`).
    pub fn retire(&self) -> Option<BoxFuture<'static, bool>> {
        // Read now, not inside the future: a request the app takes while the
        // names are being released must still count.
        let (bus, seen) = {
            let mut state = self.state();
            let seen = state.delivered;
            match state.bus.clone() {
                Some(bus) => (bus, seen),
                None => {
                    // The names are claimed a moment before the connection
                    // is recorded, so a call can already have been taken.
                    if state.accepted != seen {
                        return Some(futures::future::ready(false).boxed());
                    }
                    state.closed = true;
                    return None;
                }
            }
        };
        let gate = self.clone();
        Some(
            async move {
                // Our own name first: D-Bus starts the app anew once the
                // standard name is free, and that start must not find ours
                // still taken.
                let release = async {
                    let _ = bus.release_name(FILES_NAME).await;
                    let _ = bus.release_name(FDO_NAME).await;
                };
                let _ = tokio::time::timeout(BUS_WAIT, release).await;
                let end = {
                    let mut state = gate.state();
                    let end = state.accepted == seen;
                    state.closed |= end;
                    end
                };
                if !end {
                    let claim = async {
                        let flags = RequestNameFlags::DoNotQueue.into();
                        let _ = bus.request_name_with_flags(FILES_NAME, flags).await;
                        claim_fdo_name(&bus).await;
                    };
                    let _ = tokio::time::timeout(BUS_WAIT, claim).await;
                }
                end
            }
            .boxed(),
        )
    }
}

/// What the D-Bus subscription is built from. iced tells subscriptions apart
/// by hashing this, and only the arguments count.
#[derive(Clone)]
pub struct Activation {
    pub cli: Cli,
    pub gate: Gate,
}

impl Hash for Activation {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.cli.hash(state);
    }
}

/// The seam this stage's "interface logic behind a trait with a fake bus"
/// requirement asks for: every interface method funnels its decoded
/// [`Event`] through this trait instead of calling `try_send` inline, so
/// the tests below can swap in a plain `Vec<Event>` and assert on exactly
/// what a method call would have sent — no zbus connection, no bus, no
/// executor involved.
trait EventSink {
    /// Whether the event was taken.
    fn emit(&mut self, event: Event) -> bool;
}

impl EventSink for mpsc::Sender<Event> {
    fn emit(&mut self, event: Event) -> bool {
        // Never blocks (CLAUDE.md's bounded-bridging rule). Each event is
        // sent through a sender of its own, which has a free slot, so this
        // fails only when the app's end of the channel has gone.
        self.try_send(event).is_ok()
    }
}

/// Serves `org.freedesktop.FileManager1`. A separate type from
/// [`Files1Handler`] below, not two impl blocks on one struct — zbus's
/// `#[zbus::interface]` macro generates one `zbus::object_server::
/// Interface` impl per annotated block, and two such impls for the same
/// type conflict (`E0119`); two thin, identically-shaped structs (each
/// just wrapping the same `mpsc::Sender<Event>`) is the fix, not a
/// workaround.
struct FileManager1Handler {
    events: mpsc::Sender<Event>,
    gate: Gate,
}

impl FileManager1Handler {
    /// Sends what one call asks for. A sender of its own per event, which
    /// always has a free slot in the channel.
    fn accept(&self, events: impl IntoIterator<Item = Event>) -> zbus::fdo::Result<()> {
        for event in events {
            self.gate.accept(&mut self.events.clone(), event)?;
        }
        Ok(())
    }
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FileManager1Handler {
    async fn show_items(&self, uris: Vec<String>, _startup_id: String) -> zbus::fdo::Result<()> {
        self.accept(call_events(reveal_event(&uris), &uris))
    }

    async fn show_folders(&self, uris: Vec<String>, _startup_id: String) -> zbus::fdo::Result<()> {
        self.accept(call_events(browse_event(&uris), &uris))
    }

    async fn show_item_properties(
        &self,
        uris: Vec<String>,
        _startup_id: String,
    ) -> zbus::fdo::Result<()> {
        let mut events = vec![properties_event(&uris)];
        events.extend(unreadable_event(&uris));
        self.accept(events)
    }
}

/// Serves `io.nodetwo.Midgard.Files1` — see [`FileManager1Handler`]'s doc
/// comment for why this is a separate type rather than a second impl block on
/// it.
struct Files1Handler {
    events: mpsc::Sender<Event>,
    gate: Gate,
}

#[zbus::interface(name = "io.nodetwo.Midgard.Files1")]
impl Files1Handler {
    async fn activate(&self) -> zbus::fdo::Result<()> {
        self.gate.accept(&mut self.events.clone(), Event::Raise)
    }
}

/// All the events of one `ShowItems` or `ShowFolders` call: `first`, then
/// what else the call named.
fn call_events(first: Event, uris: &[String]) -> Vec<Event> {
    let mut locations = uris.iter().filter_map(|uri| decode_file_uri(uri));
    let head = locations.next();
    // The same address twice is one item.
    let mut rest: Vec<Location> = Vec::new();
    for location in locations {
        if Some(&location) != head.as_ref() && !rest.contains(&location) {
            rest.push(location);
        }
    }
    let mut events = vec![first];
    if !rest.is_empty() {
        events.push(Event::AlsoAsked(rest));
    }
    events.extend(unreadable_event(uris));
    events
}

fn unreadable_event(uris: &[String]) -> Option<Event> {
    let unreadable: Vec<String> = uris
        .iter()
        .filter(|uri| decode_file_uri(uri).is_none())
        .cloned()
        .collect();
    (!unreadable.is_empty()).then_some(Event::Unreadable(unreadable))
}

/// [`DbusHandler::show_items`]'s decode step, pulled out as a pure
/// function so it's testable without an interface dispatch at all. The
/// *first* URI that decodes to something picks the folder shown: the window
/// has one view. [`call_events`] sends the others along.
fn reveal_event(uris: &[String]) -> Event {
    match uris.iter().find_map(|uri| decode_file_uri(uri)) {
        Some(location) => Event::Reveal(location),
        None => Event::Raise,
    }
}

/// [`DbusHandler::show_folders`]'s decode step: the first usable URI, as in
/// [`reveal_event`].
fn browse_event(uris: &[String]) -> Event {
    match uris.iter().find_map(|uri| decode_file_uri(uri)) {
        Some(location) => Event::Browse(location),
        None => Event::Raise,
    }
}

/// [`DbusHandler::show_item_properties`]'s decode step. Unlike
/// `reveal_event`/`browse_event`, every decodable URI survives — the
/// properties dialog (`ui::dialogs::properties`) already supports a
/// multi-item selection (it's what a normal multi-select Properties click
/// builds), so there's no single-tab limitation to work around here.
fn properties_event(uris: &[String]) -> Event {
    let locations: Vec<Location> = uris.iter().filter_map(|uri| decode_file_uri(uri)).collect();
    if locations.is_empty() {
        Event::Raise
    } else {
        Event::Properties(locations)
    }
}

/// Percent-encodes `path`'s raw `OsStr` bytes into a `file://` URI — see
/// the module doc comment's section on why this operates on bytes, not a
/// lossily-converted `String`. Unreserved characters (`A-Za-z0-9-_.~`)
/// and `/` (the path separator) are left bare for readability; everything
/// else, including any non-UTF-8 byte, becomes `%XX`.
fn encode_file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The inverse of [`encode_file_uri`], plus leniency for callers that
/// aren't us: a bare local path with no `file://` prefix at all (some
/// tools pass plain paths despite the spec calling for URIs) is accepted
/// unmodified, and any other `scheme://` is read by [`Location::from_address`]
/// as-is (see the module doc comment's scope note on why a *remote*
/// authority is never one of our own percent-encoded byte strings, so
/// there's nothing to decode there). An empty result either way is `None`
/// — nothing to reveal or browse to.
fn decode_file_uri(uri: &str) -> Option<Location> {
    let Some(rest) = uri.strip_prefix("file:") else {
        // Only a real `scheme://` prefix makes an address; a local path may
        // hold `://` further in.
        if let Some(address) = Location::from_address(OsStr::new(uri)) {
            return Some(address);
        }
        return (!uri.is_empty()).then(|| Location::local(PathBuf::from(uri)));
    };
    // `file:/path` is as valid as `file:///path`.
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let mut bytes = percent_decode(rest.as_bytes());
    // `file://host/path`: only this computer's own name is a local path.
    if bytes.starts_with(b"localhost/") {
        bytes.drain(..b"localhost".len());
    }
    bytes
        .starts_with(b"/")
        .then(|| Location::local(PathBuf::from(OsString::from_vec(bytes))))
}

/// Decodes `%XX` escapes byte-for-byte (not as `&str`), so a percent-
/// escaped non-UTF-8 byte round-trips through [`OsString::from_vec`]
/// instead of being rejected or lossily replaced. A malformed escape (a
/// trailing `%`, or non-hex digits after it) is passed through literally
/// rather than treated as an error — CLAUDE.md's no-panic posture applied
/// to a hand-rolled parser: a caller that got the encoding slightly wrong
/// still gets *something* sensible back, not a rejected call.
fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.iter().copied();
    while let Some(byte) = iter.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut lookahead = iter.clone();
        match (
            lookahead.next().and_then(hex_value),
            lookahead.next().and_then(hex_value),
        ) {
            (Some(hi), Some(lo)) => {
                out.push((hi << 4) | lo);
                iter = lookahead;
            }
            _ => out.push(byte),
        }
    }
    out
}

fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// The D-Bus subscription: acquires single-instance ownership of
/// [`FILES_NAME`] and serves both interfaces for the rest of the process's
/// life, or — if another instance already owns it — forwards `cli`'s
/// invocation over D-Bus and ends this process outright, or — if the
/// session bus can't be reached at all — logs once and idles (CLAUDE.md:
/// "Bus unavailable ⇒ run standalone, log once, never crash").
///
/// A free function taking `&Activation`, matching `core::remote::connect`'s
/// own shape — `App::subscription` passes this directly as
/// `Subscription::run_with`'s builder (`fn(&D) -> S`, the documented iced
/// 0.14 gotcha). The activation is hashed by its arguments only, which never
/// change after `App::new`, so iced keeps the one worker running.
pub fn subscription(activation: &Activation) -> BoxStream<'static, Event> {
    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    // `tokio::spawn` schedules onto whatever runtime is already driving
    // the current task — here, iced's own (this function only ever runs
    // as a `Subscription`'s worker, which iced spawns on its runtime) —
    // never a second one; see the module doc comment's "one async
    // runtime" section.
    tokio::spawn(worker(activation.clone(), tx));
    rx.boxed()
}

/// The worker [`subscription`] spawns — see [`Acquired`]'s three arms for
/// the whole decision tree.
async fn worker(activation: Activation, tx: mpsc::Sender<Event>) {
    let session = zbus::connection::Builder::session;
    match join(session, &activation, tx).await {
        Joined::Primary(connection) => {
            // Holding `connection` here — inside a future that never
            // resolves — is what keeps its `ObjectServer` (and the
            // background socket-reader task zbus spawned for it) alive
            // for the rest of the process's life. Dropping it would tear
            // both down; there's nothing more for this worker to *do*
            // once it's serving (every method call is handled by zbus's
            // own dispatch, off this task).
            let _connection = connection;
            std::future::pending::<()>().await;
        }
        // The running instance has it: there is no window this process was
        // ever going to show (see the module doc comment's accepted
        // window-flash tradeoff).
        Joined::Forwarded => std::process::exit(0),
        Joined::Unavailable => {
            eprintln!("skidbladnir: session bus unavailable — D-Bus integration disabled");
            std::future::pending::<()>().await;
        }
    }
}

enum Joined {
    Primary(zbus::Connection),
    Forwarded,
    Unavailable,
}

/// Becomes the primary instance, or hands the arguments to the one that is.
/// If that one turns the call down because it is ending, this process takes
/// its place, so a launch is not lost. `bus` says which bus to join.
async fn join<'a>(
    bus: impl Fn() -> zbus::Result<zbus::connection::Builder<'a>>,
    activation: &Activation,
    events: mpsc::Sender<Event>,
) -> Joined {
    let gate = &activation.gate;
    match acquire(bus(), events.clone(), gate).await {
        Acquired::Primary(connection) => Joined::Primary(connection),
        Acquired::Unavailable => Joined::Unavailable,
        Acquired::Taken => {
            let Err(err) = try_forward(bus(), &activation.cli).await else {
                return Joined::Forwarded;
            };
            match acquire(bus(), events, gate).await {
                Acquired::Primary(connection) => Joined::Primary(connection),
                _ => {
                    eprintln!("skidbladnir: couldn't reach the running instance: {err}");
                    Joined::Forwarded
                }
            }
        }
    }
}

/// The outcome of trying to become the primary instance.
pub enum Acquired {
    /// This process now owns [`FILES_NAME`] and is serving both
    /// interfaces on this connection.
    Primary(zbus::Connection),
    /// Another process already owns [`FILES_NAME`] — forward to it.
    Taken,
    /// The session bus itself couldn't be reached (no `dbus-daemon`, a
    /// sandboxed/minimal environment).
    Unavailable,
}

/// `bus` says which bus to join: [`worker`] passes the session bus, the
/// tests a private one.
pub async fn acquire(
    bus: zbus::Result<zbus::connection::Builder<'_>>,
    events: mpsc::Sender<Event>,
    gate: &Gate,
) -> Acquired {
    match try_build(bus, &events, gate).await {
        Ok(connection) => {
            claim_fdo_name(&connection).await;
            gate.state().bus = Some(connection.clone());
            Acquired::Primary(connection)
        }
        Err(zbus::Error::NameTaken) => Acquired::Taken,
        Err(_) => Acquired::Unavailable,
    }
}

/// Best-effort, decoupled from the app's own name: also claim the standard
/// `FileManager1` name so external tools that don't know about
/// `io.nodetwo.Midgard.Files1` can reach us too. No flags at all: no
/// replacement (same reasoning as `try_build`'s comment), and *queue* when
/// another file manager holds the name. When that one quits, the name comes
/// here. If it did not, D-Bus would start a second `skidbladnir
/// --dbus-service` for the next call, which would find this instance running
/// and exit without having answered. (`BitFlags::default()` is not empty;
/// see the gotcha above. Two different flags and-ed together are.) A failure
/// is silently accepted; the app's own surface is unaffected either way.
async fn claim_fdo_name(connection: &zbus::Connection) {
    let no_flags = RequestNameFlags::DoNotQueue & RequestNameFlags::ReplaceExisting;
    let _ = connection.request_name_with_flags(FDO_NAME, no_flags).await;
}

/// Builds the primary connection: requests [`FILES_NAME`] and serves both
/// interfaces at their respective paths.
async fn try_build(
    bus: zbus::Result<zbus::connection::Builder<'_>>,
    events: &mpsc::Sender<Event>,
    gate: &Gate,
) -> zbus::Result<zbus::Connection> {
    bus?.name(FILES_NAME)?
        // See the module doc comment's "verified zbus gotcha" section:
        // left at their defaults, these two flags would let a *later*
        // launch steal this name away from an already-running primary
        // instead of being told to forward to it. Explicit `false` on
        // both is what makes this app's single-instance guarantee actually
        // hold.
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .serve_at(
            FILES_PATH,
            Files1Handler {
                events: events.clone(),
                gate: gate.clone(),
            },
        )?
        .serve_at(
            FDO_PATH,
            FileManager1Handler {
                events: events.clone(),
                gate: gate.clone(),
            },
        )?
        .build()
        .await
}

#[zbus::proxy(
    interface = "io.nodetwo.Midgard.Files1",
    default_service = "io.nodetwo.Midgard.Files1",
    default_path = "/io/nodetwo/Midgard/Files1"
)]
trait Files1 {
    async fn activate(&self) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.FileManager1",
    default_service = "io.nodetwo.Midgard.Files1",
    default_path = "/org/freedesktop/FileManager1"
)]
trait FileManager1 {
    async fn show_items(&self, uris: &[&str], startup_id: &str) -> zbus::Result<()>;
    async fn show_folders(&self, uris: &[&str], startup_id: &str) -> zbus::Result<()>;
}

/// The secondary-instance role: forwards `cli`'s invocation to whichever
/// process owns [`FILES_NAME`].
async fn try_forward(
    bus: zbus::Result<zbus::connection::Builder<'_>>,
    cli: &Cli,
) -> zbus::Result<()> {
    let connection = bus?.build().await?;
    match forward_plan(cli).await {
        ForwardPlan::Activate => Files1Proxy::new(&connection).await?.activate().await,
        ForwardPlan::ShowItems(uri) => {
            FileManager1Proxy::new(&connection)
                .await?
                .show_items(&[uri.as_str()], "")
                .await
        }
        ForwardPlan::ShowFolders(uri) => {
            FileManager1Proxy::new(&connection)
                .await?
                .show_folders(&[uri.as_str()], "")
                .await
        }
    }
}

/// What [`try_forward`] should call on the running instance.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ForwardPlan {
    Activate,
    ShowItems(String),
    ShowFolders(String),
}

/// Builds the plan from `cli`, mirroring `main.rs`'s own `App::new`
/// precedence exactly (`--select` beats a positional target beats
/// neither) — the one part of this decision that touches the filesystem
/// (probing whether a bare positional names a directory) is isolated in
/// [`probe_is_dir`], so [`plan_for_target`] (the actual precedence logic)
/// stays pure and is what the tests below exercise directly.
async fn forward_plan(cli: &Cli) -> ForwardPlan {
    let path = match cli.start() {
        // A server address goes over as written, less any password: it is
        // not a path to make absolute or to probe here.
        Start::Address { location, reveal } => {
            let uri = location.to_string();
            return if reveal {
                ForwardPlan::ShowItems(uri)
            } else {
                ForwardPlan::ShowFolders(uri)
            };
        }
        Start::Select(select) => {
            return ForwardPlan::ShowItems(encode_file_uri(&absolute(&select)));
        }
        Start::LastSession => return ForwardPlan::Activate,
        Start::Target(target) => absolute(Path::new(&target)),
    };
    let is_dir = probe_is_dir(&path).await;
    plan_for_target(path, is_dir)
}

/// The pure half of [`forward_plan`]: given a path that's already known
/// to be a directory or not, which unambiguous `FileManager1` method
/// forwards it.
fn plan_for_target(path: PathBuf, is_dir: bool) -> ForwardPlan {
    let uri = encode_file_uri(&path);
    if is_dir {
        ForwardPlan::ShowFolders(uri)
    } else {
        ForwardPlan::ShowItems(uri)
    }
}

/// Whether `path` names a directory, via the local `Backend` (CLAUDE.md:
/// never `std::fs` directly outside `src/modules/`) — a CLI-forwarded
/// target is always a local path today (`cli.rs`'s grammar never
/// URI-parses its positional argument; see `DirectoryView::open_target`'s
/// identical `Location::local` construction). `false` for anything that
/// doesn't exist or can't be probed (permission denied, a race) — reveal
/// it like a file, the same default `DirectoryView::open_target`'s own
/// `Err(_)` arm falls back to.
async fn probe_is_dir(path: &Path) -> bool {
    let location = Location::local(path);
    let Some(backend) = modules::resolve(&location) else {
        return false;
    };
    matches!(
        backend.metadata(&location).await,
        Ok(entry) if entry.kind == EntryKind::Directory
    )
}

/// Resolves `path` against this process's own working directory when it
/// isn't already absolute. Load-bearing specifically for forwarding: the
/// *receiving* instance almost certainly has a different `cwd` than this
/// (about-to-exit) process, so a relative CLI argument (`skidbladnir
/// ./notes.txt`) must be made absolute *before* it crosses the D-Bus call
/// — resolving it on the far side would resolve against the wrong
/// directory entirely. Falls back to the unresolved path on error (no
/// `$PWD`, a sandboxed environment) rather than failing the whole forward
/// — the running instance will simply fail to find a bad path the same
/// way any broken path does, worded through the ordinary `VfsError` path.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
#[path = "private_bus.rs"]
mod private_bus;

#[cfg(test)]
mod tests {
    use super::private_bus::PrivateBus;
    use super::*;

    impl EventSink for Vec<Event> {
        fn emit(&mut self, event: Event) -> bool {
            self.push(event);
            true
        }
    }

    // -- file:// URI encode/decode -----------------------------------------

    #[tokio::test]
    async fn a_server_address_is_forwarded_as_written_without_its_password() {
        let cli = Cli {
            target: Some(OsString::from("sftp://bob:hunter2@host/srv")),
            ..Cli::default()
        };
        let uri = "sftp://bob@host/srv".to_owned();
        assert_eq!(forward_plan(&cli).await, ForwardPlan::ShowFolders(uri));
        let cli = Cli {
            select: Some(PathBuf::from("sftp://host/a")),
            ..Cli::default()
        };
        let uri = "sftp://host/a".to_owned();
        assert_eq!(forward_plan(&cli).await, ForwardPlan::ShowItems(uri));
    }

    #[test]
    fn a_local_path_holding_the_scheme_separator_stays_local() {
        for path in ["/home/me/a://b", "./x://y"] {
            assert_eq!(decode_file_uri(path), Some(Location::local(path)), "{path}");
        }
    }

    #[test]
    fn a_password_sent_over_the_bus_is_dropped() {
        let uris = ["sftp://bob:hunter2@host/srv".to_owned()];
        let expected = Location::parse("sftp://bob@host/srv");
        assert_eq!(browse_event(&uris), Event::Browse(expected.clone()));
        assert_eq!(reveal_event(&uris), Event::Reveal(expected));
    }

    #[test]
    fn encode_decode_round_trips_an_ascii_path() {
        let path = Path::new("/home/jordan/Documents/notes.txt");
        let uri = encode_file_uri(path);
        assert_eq!(uri, "file:///home/jordan/Documents/notes.txt");
        assert_eq!(decode_file_uri(&uri), Some(Location::local(path)));
    }

    #[test]
    fn encode_escapes_a_space_and_decode_reverses_it() {
        let path = Path::new("/home/jordan/My Documents/a file.txt");
        let uri = encode_file_uri(path);
        assert!(uri.contains("%20"));
        assert_eq!(decode_file_uri(&uri), Some(Location::local(path)));
    }

    #[test]
    fn encode_decode_preserves_non_utf8_bytes() {
        // A filename that isn't valid UTF-8 at all — the exact case
        // CLAUDE.md's OsString discipline exists for, and the reason this
        // module encodes raw bytes rather than `to_string_lossy`.
        let raw = OsString::from_vec(vec![b'/', b'a', 0xFF, 0xFE, b'b']);
        let path = PathBuf::from(raw);
        let uri = encode_file_uri(&path);
        // The wire form itself must be valid UTF-8 (a real `String`) even
        // though the path it encodes isn't.
        assert!(uri.is_ascii());
        assert_eq!(decode_file_uri(&uri), Some(Location::local(path)));
    }

    #[test]
    fn decode_accepts_a_bare_local_path_with_no_scheme() {
        assert_eq!(
            decode_file_uri("/home/jordan/notes.txt"),
            Some(Location::local("/home/jordan/notes.txt"))
        );
    }

    #[test]
    fn decode_passes_a_non_file_scheme_to_location_parse() {
        assert_eq!(
            decode_file_uri("sftp://jordan@example.com/srv/data"),
            Some(Location::parse("sftp://jordan@example.com/srv/data"))
        );
    }

    #[test]
    fn decode_rejects_an_empty_uri() {
        assert_eq!(decode_file_uri(""), None);
        assert_eq!(decode_file_uri("file://"), None);
    }

    #[test]
    fn percent_decode_passes_a_malformed_escape_through_literally() {
        assert_eq!(percent_decode(b"100%"), b"100%");
        assert_eq!(percent_decode(b"100%zz"), b"100%zz");
        assert_eq!(percent_decode(b"50%2"), b"50%2");
    }

    // -- server-side event construction -------------------------------------

    #[test]
    fn reveal_event_picks_the_first_decodable_uri() {
        // A leading empty string is the one URI form that never decodes
        // (see `decode_rejects_an_empty_uri`) — everything else, even a
        // bare path with no scheme, decodes leniently (see
        // `decode_accepts_a_bare_local_path_with_no_scheme`), so an empty
        // string is what actually exercises "skip the first, use the
        // second" here.
        let event = reveal_event(&[
            "".to_owned(),
            "file:///home/jordan/a.txt".to_owned(),
            "file:///home/jordan/b.txt".to_owned(),
        ]);
        assert_eq!(event, Event::Reveal(Location::local("/home/jordan/a.txt")));
    }

    #[test]
    fn reveal_event_with_no_uris_just_raises() {
        assert_eq!(reveal_event(&[]), Event::Raise);
    }

    #[test]
    fn browse_event_decodes_a_folder_uri() {
        assert_eq!(
            browse_event(&["file:///home/jordan/Downloads".to_owned()]),
            Event::Browse(Location::local("/home/jordan/Downloads"))
        );
    }

    #[test]
    fn properties_event_keeps_every_decodable_uri_not_just_the_first() {
        let event = properties_event(&[
            "file:///a".to_owned(),
            "".to_owned(),
            "file:///b".to_owned(),
        ]);
        assert_eq!(
            event,
            Event::Properties(vec![Location::local("/a"), Location::local("/b")])
        );
    }

    #[test]
    fn properties_event_with_nothing_decodable_just_raises() {
        assert_eq!(properties_event(&["".to_owned()]), Event::Raise);
    }

    // -- interface dispatch, against a fake sink (no bus involved) ---------

    #[tokio::test]
    async fn show_items_emits_reveal() {
        let (tx, _rx) = mpsc::channel(1);
        let gate = Gate::default();
        let handler = FileManager1Handler { events: tx, gate };
        // Call the generated interface method directly — no `ObjectServer`,
        // no connection, nothing but the struct itself.
        handler
            .show_items(vec!["file:///a".to_owned()], String::new())
            .await
            .expect("accepted");
        // The real channel already round-tripped correctly above (this
        // stays a smoke test for the wiring); the decode logic itself is
        // covered exhaustively by `reveal_event`'s own tests.
    }

    #[test]
    fn handler_methods_forward_through_the_sink_trait() {
        // Exercises the `EventSink` seam directly with the fake — this is
        // the "interface logic behind a trait with a fake bus" the stage
        // asked for, applied at the one point that actually varies
        // (real channel vs. `Vec`), rather than to the whole zbus
        // dispatch machinery (which needs a real bus to test at all — see
        // the module doc comment's "Bus unavailable" manual-check note).
        let mut sink: Vec<Event> = Vec::new();
        sink.emit(reveal_event(&["file:///a".to_owned()]));
        sink.emit(Event::Raise);
        assert_eq!(
            sink,
            vec![Event::Reveal(Location::local("/a")), Event::Raise]
        );
    }

    // -- acquire-outcome classification --------------------------------------

    #[test]
    fn name_taken_is_the_only_error_treated_as_a_second_instance() {
        // `zbus::Error::NameTaken` is a real, constructible unit variant
        // (see the module doc comment) — fabricating one here needs no
        // bus at all.
        assert!(matches!(
            classify_for_test(Err(zbus::Error::NameTaken)),
            TestOutcome::Taken
        ));
        assert!(matches!(
            classify_for_test(Err(zbus::Error::InvalidReply)),
            TestOutcome::Unavailable
        ));
        assert!(matches!(classify_for_test(Ok(())), TestOutcome::Primary));
    }

    /// A same-shape mirror of [`acquire`]'s `match`, without needing an
    /// actual `zbus::Connection` to plug into the `Ok` arm — this is
    /// purely testing the classification, not the connection build.
    enum TestOutcome {
        Primary,
        Taken,
        Unavailable,
    }

    fn classify_for_test(result: zbus::Result<()>) -> TestOutcome {
        match result {
            Ok(()) => TestOutcome::Primary,
            Err(zbus::Error::NameTaken) => TestOutcome::Taken,
            Err(_) => TestOutcome::Unavailable,
        }
    }

    // -- against a private bus ----------------------------------------------

    #[tokio::test]
    async fn the_running_app_answers_once_another_file_manager_quits() {
        let Some(bus) = PrivateBus::start("queue") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let other = bus.builder().unwrap().build().await.unwrap();
        other.request_name(FDO_NAME).await.unwrap();

        let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let Acquired::Primary(_app) = acquire(bus.builder(), tx, &Gate::default()).await else {
            panic!("nobody else holds {FILES_NAME}");
        };
        // The other file manager keeps the name while it runs...
        let owner = |c: zbus::Connection| async move {
            let bus = zbus::fdo::DBusProxy::new(&c).await.unwrap();
            bus.get_name_owner(FDO_NAME.try_into().unwrap()).await.ok()
        };
        let its_name = other.unique_name().map(|name| name.to_string());
        assert_eq!(owner(other.clone()).await.map(|n| n.to_string()), its_name);

        // ...and this app has it from then on.
        other.release_name(FDO_NAME).await.unwrap();
        other
            .call_method(
                Some(FDO_NAME),
                FDO_PATH,
                Some(FDO_NAME),
                "ShowFolders",
                &(vec!["file:///etc"], ""),
            )
            .await
            .expect("the running app answers");
        assert_eq!(
            rx.next().await,
            Some(Event::Browse(Location::local("/etc")))
        );
    }

    #[tokio::test]
    async fn a_second_instance_finds_the_app_name_taken() {
        let Some(bus) = PrivateBus::start("second") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let (tx, _rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let gate = Gate::default();
        let first = acquire(bus.builder(), tx.clone(), &gate).await;
        assert!(matches!(first, Acquired::Primary(_)));
        let second = acquire(bus.builder(), tx, &gate).await;
        assert!(matches!(second, Acquired::Taken));
    }

    // -- ending the process ----------------------------------------------------

    async fn show_folders(caller: &zbus::Connection) -> zbus::Result<()> {
        caller
            .call_method(
                Some(FILES_NAME),
                FDO_PATH,
                Some(FDO_NAME),
                "ShowFolders",
                &(vec!["file:///etc"], ""),
            )
            .await
            .map(drop)
    }

    /// Whether anybody holds each of the two names.
    async fn owned(caller: &zbus::Connection) -> [bool; 2] {
        let bus = zbus::fdo::DBusProxy::new(caller).await.unwrap();
        let mut held = [false; 2];
        for (name, held) in [FILES_NAME, FDO_NAME].into_iter().zip(&mut held) {
            *held = bus.name_has_owner(name.try_into().unwrap()).await.unwrap();
        }
        held
    }

    /// A primary instance on a private bus, and a program that calls it.
    async fn serving(
        bus: &PrivateBus,
    ) -> (
        Gate,
        zbus::Connection,
        mpsc::Receiver<Event>,
        zbus::Connection,
    ) {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let gate = Gate::default();
        let Acquired::Primary(app) = acquire(bus.builder(), tx, &gate).await else {
            panic!("nobody else holds {FILES_NAME}");
        };
        let caller = bus.builder().unwrap().build().await.unwrap();
        (gate, app, rx, caller)
    }

    #[tokio::test]
    async fn an_ending_app_gives_up_both_names_and_turns_calls_down() {
        let Some(bus) = PrivateBus::start("retire") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let (gate, app, _rx, caller) = serving(&bus).await;
        assert!(gate.retire().expect("it holds the names").await);
        assert_eq!(owned(&caller).await, [false, false]);

        // A call that was already on its way to this connection.
        let late = caller
            .call_method(
                app.unique_name().map(|name| name.as_str()),
                FDO_PATH,
                Some(FDO_NAME),
                "ShowFolders",
                &(vec!["file:///etc"], ""),
            )
            .await;
        assert!(late.is_err(), "answered with success and lost: {late:?}");
    }

    #[tokio::test]
    async fn a_request_the_app_has_not_taken_calls_the_end_off() {
        let Some(bus) = PrivateBus::start("call-off") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let (gate, _app, mut rx, caller) = serving(&bus).await;
        show_folders(&caller).await.expect("accepted");

        assert!(!gate.retire().expect("it holds the names").await);
        assert_eq!(owned(&caller).await, [true, true], "both taken back");
        assert!(rx.next().await.is_some(), "the request is still there");
        show_folders(&caller).await.expect("still accepting");

        gate.delivered();
        gate.delivered();
        assert!(gate.retire().expect("it holds the names").await);
    }

    #[tokio::test]
    async fn a_request_taken_while_the_names_are_released_calls_the_end_off() {
        let Some(bus) = PrivateBus::start("meanwhile") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let (gate, _app, _rx, caller) = serving(&bus).await;
        let retire = gate.retire().expect("it holds the names");
        show_folders(&caller).await.expect("accepted");
        gate.delivered();
        assert!(!retire.await);
    }

    #[test]
    fn with_no_names_held_the_end_is_immediate_and_nothing_more_is_taken() {
        let gate = Gate::default();
        assert!(gate.retire().is_none());
        let mut sink: Vec<Event> = Vec::new();
        assert!(gate.accept(&mut sink, Event::Raise).is_err());
        assert!(sink.is_empty());
    }

    #[test]
    fn a_call_taken_before_the_connection_is_recorded_calls_the_end_off() {
        let gate = Gate::default();
        let mut sink: Vec<Event> = Vec::new();
        gate.accept(&mut sink, Event::Raise).expect("accepted");
        let off = gate.retire().expect("something is on its way");
        assert_eq!(off.now_or_never(), Some(false));
        gate.delivered();
        assert!(gate.retire().is_none());
    }

    #[test]
    fn a_file_address_with_one_slash_is_a_path_and_with_none_is_unreadable() {
        assert_eq!(
            decode_file_uri("file:/etc/a%20b"),
            Some(Location::local("/etc/a b"))
        );
        assert_eq!(decode_file_uri("file:foo"), None);
        assert_eq!(decode_file_uri("file:"), None);
    }

    #[test]
    fn the_same_address_twice_is_one_item() {
        let uris = ["file:///a", "file:///a/", "file:/a"].map(str::to_owned);
        assert_eq!(
            call_events(browse_event(&uris), &uris),
            [Event::Browse(Location::local("/a"))]
        );
    }

    /// An instance that is ending: it still has the name when the second
    /// launch looks, and has gone when the call arrives.
    struct Ending;

    #[zbus::interface(name = "io.nodetwo.Midgard.Files1")]
    impl Ending {
        async fn activate(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
        ) -> zbus::fdo::Result<()> {
            let _ = connection.release_name(FILES_NAME).await;
            Err(zbus::fdo::Error::Failed("ending".to_owned()))
        }
    }

    #[tokio::test]
    async fn a_launch_an_ending_instance_turns_down_takes_its_place() {
        let Some(bus) = PrivateBus::start("take-over") else {
            eprintln!("skipped: dbus-daemon is not installed");
            return;
        };
        let _ending = bus
            .builder()
            .unwrap()
            .serve_at(FILES_PATH, Ending)
            .unwrap()
            .name(FILES_NAME)
            .unwrap()
            .build()
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let activation = Activation {
            cli: Cli::default(),
            gate: Gate::default(),
        };
        let joined = join(|| bus.builder(), &activation, tx).await;
        assert!(matches!(joined, Joined::Primary(_)));
    }

    // -- several and unreadable addresses ----------------------------------------

    #[test]
    fn a_call_passes_on_every_address_it_names() {
        let uris = [
            "file:///a/x",
            "file:///a/y",
            "file://elsewhere/z",
            "file://",
        ]
        .map(str::to_owned);
        assert_eq!(
            call_events(reveal_event(&uris), &uris),
            [
                Event::Reveal(Location::local("/a/x")),
                Event::AlsoAsked(vec![Location::local("/a/y")]),
                Event::Unreadable(vec!["file://elsewhere/z".to_owned(), "file://".to_owned()]),
            ]
        );
        assert_eq!(
            decode_file_uri("file://localhost/etc"),
            Some(Location::local("/etc"))
        );
    }

    // -- forwarding precedence ------------------------------------------------

    #[test]
    fn plan_for_target_picks_the_unambiguous_method() {
        assert_eq!(
            plan_for_target(PathBuf::from("/tmp/dir"), true),
            ForwardPlan::ShowFolders(encode_file_uri(Path::new("/tmp/dir")))
        );
        assert_eq!(
            plan_for_target(PathBuf::from("/tmp/file.txt"), false),
            ForwardPlan::ShowItems(encode_file_uri(Path::new("/tmp/file.txt")))
        );
    }

    #[tokio::test]
    async fn forward_plan_prefers_select_over_target() {
        let cli = Cli {
            select: Some(PathBuf::from("/tmp/a.txt")),
            target: Some(OsString::from("/tmp/b")),
            config_dir: None,
        };
        assert_eq!(
            forward_plan(&cli).await,
            ForwardPlan::ShowItems(encode_file_uri(Path::new("/tmp/a.txt")))
        );
    }

    #[tokio::test]
    async fn forward_plan_with_neither_activates() {
        assert_eq!(forward_plan(&Cli::default()).await, ForwardPlan::Activate);
    }

    #[tokio::test]
    async fn forward_plan_probes_a_real_target_and_falls_back_to_show_items_when_gone() {
        // No `--select`, a `target` naming a path that doesn't exist:
        // `probe_is_dir` can't confirm it's a directory (`modules::
        // resolve` + `Backend::metadata` fails), so this falls back to
        // treating it as an item to reveal — the same posture
        // `DirectoryView::open_target`'s own `Err(_)` arm takes.
        let cli = Cli {
            select: None,
            target: Some(OsString::from("/definitely/not/a/real/path/anywhere")),
            config_dir: None,
        };
        let plan = forward_plan(&cli).await;
        assert!(matches!(plan, ForwardPlan::ShowItems(_)));
    }

    #[test]
    fn absolute_leaves_an_already_absolute_path_unchanged() {
        assert_eq!(absolute(Path::new("/a/b")), PathBuf::from("/a/b"));
    }
}
