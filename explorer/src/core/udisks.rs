//! UDisks2 mount discovery: which user-relevant filesystems are currently
//! mounted, fed to the places sidebar as a live stream. iced-free, like
//! every other `core/` module — `ui::sidebar` is the only thing that turns
//! a snapshot into widgets.
//!
//! # The `MountsSource` seam (CLAUDE.md: "D-Bus … behind traits with
//! fakes")
//!
//! [`MountsSource`] is the trait: [`UdisksMounts`] is the real zbus-backed
//! implementation, [`FakeMountsSource`] drives it from a plain, pre-scripted
//! `Vec` of snapshots for unit tests. Nothing in this crate needs a real
//! bus to exercise "a drive gets plugged in, then unplugged" — see this
//! module's own tests, and `ui::sidebar`'s.
//!
//! # Which mounted filesystems are listed
//!
//! What a person would call a drive: a stick, a card, an extra disk. Not the
//! disk the system runs from (whatever is mounted at `/`, with all its other
//! mount points), and not a system directory that has a filesystem of its
//! own (`/home`, `/boot`, `/var`, …). See [`is_listed`].
//!
//! # Why whole-snapshot-replace, not fine-grained add/remove signals
//!
//! Follows the same ObjectManager fan-in shape `saola-panel`'s
//! `bluetooth.rs`/`network.rs` establish (see their module docs for the
//! fuller teaching note): UDisks reports adds, removes, and property
//! changes (a drive's label, its `Removable` flag) through three different
//! signals. Rather than hand-maintaining a partial mirror of its object
//! tree — a separate bug lurking behind each signal shape — every signal
//! here triggers one `GetManagedObjects()` re-read and the whole mount
//! list is rebuilt from scratch. A udisks tree is a handful of objects, so
//! one extra round trip per event is cheap, and the rebuilt snapshot is
//! immune to partial-update bugs by construction. This is still strictly
//! **signal-driven, never a poll** (CLAUDE.md) — every rebuild is a
//! *response to a bus signal*, nothing here ticks.
//!
//! No UDisks on the bus, and nothing currently mounted, both look the same
//! to the consumer: no drives, and the sidebar's mounts section simply
//! doesn't render (CLAUDE.md's degrade-to-nothing rule).
//!
//! # When something fails
//!
//! - No bus, or no disk service at the first reading: the feed ends, with one
//!   line for the log.
//! - The service stops: its drives leave the list. The bus says when it is
//!   back (`NameOwnerChanged`), and the list is read again. Only the first
//!   reading may start the service: a later one must not bring back a service
//!   that somebody stopped.
//! - Another error reply to a later reading: the list stays as it was, one
//!   line is logged, and the next signal asks again.
//! - The bus connection is lost: the feed ends, after sending an empty list
//!   so that no drive stays listed that could never be taken away again.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::pin::pin;

use futures::SinkExt;
use futures::channel::mpsc;
use futures::future::{self, Either, FutureExt};
use futures::stream::{self, BoxStream, StreamExt};
use zbus::fdo::ManagedObjects;
use zbus::names::OwnedInterfaceName;
use zbus::proxy::MethodFlags;
use zbus::zvariant::{Array, ObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

/// UDisks2's D-Bus service name — a **system** service, like UPower and
/// BlueZ.
const UDISKS_SERVICE: &str = "org.freedesktop.UDisks2";

/// Where the service keeps its object manager; every object of its own is
/// below it. It answers nowhere else, `/` included.
const UDISKS_PATH: &str = "/org/freedesktop/UDisks2";

/// The bus itself, which says who owns a service name.
const BUS_SERVICE: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

const FILESYSTEM_INTERFACE: &str = "org.freedesktop.UDisks2.Filesystem";
const BLOCK_INTERFACE: &str = "org.freedesktop.UDisks2.Block";
const DRIVE_INTERFACE: &str = "org.freedesktop.UDisks2.Drive";

/// How many pending snapshots [`UdisksMounts::watch`]'s bridge channel
/// buffers before a slow consumer would block the worker — mirrors
/// `modules::local`'s `WATCH_CHANNEL_CAPACITY` and the panel's D-Bus
/// modules (`battery.rs`/`bluetooth.rs`'s `iced::stream::channel(8, ..)`):
/// a handful of in-flight snapshots is plenty, since each one already
/// supersedes the last (CLAUDE.md's bounded-channel rule).
const MOUNTS_CHANNEL_CAPACITY: usize = 8;

/// How many of the service's signals wait to be looked at. It is no limit on
/// a burst: [`run`] empties the queue even while it waits for a reply.
const SIGNAL_QUEUE_CAPACITY: usize = 64;

/// A filesystem mounted below one of these was mounted for a person, so it is
/// always listed (`/run/media` is where UDisks itself mounts).
const DRIVE_DIRECTORIES: [&str; 3] = ["/media", "/mnt", "/run/media"];

/// A filesystem mounted at or below one of these is part of the system.
const SYSTEM_DIRECTORIES: [&str; 11] = [
    "/boot", "/efi", "/etc", "/nix", "/opt", "/root", "/run", "/srv", "/tmp", "/usr", "/var",
];

/// One currently-mounted, user-relevant filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The filesystem's label if it has one (UDisks' `Block.IdLabel`),
    /// else a fallback derived from the mount point.
    pub label: String,
    /// Where it's mounted — sidebar clicks navigate here via
    /// [`crate::core::vfs::Location::local`].
    pub mount_point: PathBuf,
    /// Whether the underlying drive reports itself as removable
    /// (`Drive.Removable`) — the sidebar picks between the hard-drive and
    /// USB-stick glyphs on this (`crate::icons::for_mount`), never a
    /// color (style guide §1: shape, never hue).
    pub removable: bool,
}

/// The CLAUDE.md-mandated seam: real udisks access lives entirely behind
/// this trait, so nothing that consumes it needs a bus to be tested.
pub trait MountsSource: Send + Sync {
    /// A stream of full mount-list snapshots — see the module docs for why
    /// whole-snapshot-replace, not per-mount add/remove events. An empty or
    /// immediately-ended stream is exactly "no mounts to show", covering
    /// both "udisks isn't on the bus" and "nothing is mounted right now".
    fn watch(&self) -> BoxStream<'static, Vec<Mount>>;
}

/// The real implementation, backed by a live system-bus connection to
/// `org.freedesktop.UDisks2`.
pub struct UdisksMounts;

impl MountsSource for UdisksMounts {
    fn watch(&self) -> BoxStream<'static, Vec<Mount>> {
        let (tx, rx) = mpsc::channel(MOUNTS_CHANNEL_CAPACITY);
        // Detached, same posture as `modules::local::LocalBackend::watch`'s
        // spawned inotify-translation task: the returned `rx` governs how
        // long this runs. Runs on the shared tokio runtime iced's own
        // `tokio` feature provides (CLAUDE.md: "one async runtime") — this
        // is called from inside `ui::sidebar`'s `Subscription::run`
        // builder, which iced polls on that runtime.
        tokio::spawn(watch_udisks(tx));
        rx.boxed()
    }
}

/// Drives [`MountsSource`] from a fixed, pre-scripted sequence of
/// snapshots. Building one with the snapshots a real udisks session would
/// emit for "a drive gets plugged in, then unplugged" and asserting the
/// stream yields them in order is the whole "fake-driven mount add/remove"
/// unit test PLAN.md calls for — no bus of any kind involved.
pub struct FakeMountsSource {
    snapshots: Vec<Vec<Mount>>,
}

impl FakeMountsSource {
    pub fn new(snapshots: Vec<Vec<Mount>>) -> Self {
        FakeMountsSource { snapshots }
    }
}

impl MountsSource for FakeMountsSource {
    fn watch(&self) -> BoxStream<'static, Vec<Mount>> {
        stream::iter(self.snapshots.clone()).boxed()
    }
}

/// The worker proper: connect to the system bus and run the [`feed`] until it
/// is over, logging the one line that says why.
async fn watch_udisks(mut sender: mpsc::Sender<Vec<Mount>>) {
    // System bus: udisksd (like UPower and BlueZ) is a system service.
    let connection = Connection::system().await;
    let log = |err: &zbus::Error| eprintln!("skidbladnir: could not list the drives: {err}");
    if let Some(err) = feed(connection, &mut sender, log).await {
        eprintln!("skidbladnir: the list of drives has stopped: {err}");
    }
}

/// The feed on an already-opened bus connection, so that a test can point it
/// at a private bus. Returns why the feed is over, for the log, or `None`
/// when nothing went wrong (the consumer went away). `log` is told about a
/// failure the feed lives through.
///
/// Returning drops `sender`, which ends the stream [`UdisksMounts::watch`]
/// returned.
async fn feed(
    connection: zbus::Result<Connection>,
    sender: &mut mpsc::Sender<Vec<Mount>>,
    log: impl Fn(&zbus::Error) + Send,
) -> Option<zbus::Error> {
    let mut last_sent = Vec::new();
    let result = match connection {
        Ok(connection) => run(&connection, sender, &mut last_sent, log).await,
        Err(err) => Err(err),
    };
    let err = result.err()?;
    // Nobody would ever take these drives off the list again.
    if !last_sent.is_empty() {
        let _ = sender.send(Vec::new()).await;
    }
    Some(err)
}

/// Reads the drives and sends a snapshot each time they change, until the
/// consumer goes away (`Ok`) or the feed cannot go on (`Err`, see the module
/// docs). `last_sent` is left holding what the consumer was told last.
async fn run(
    connection: &Connection,
    sender: &mut mpsc::Sender<Vec<Mount>>,
    last_sent: &mut Vec<Mount>,
    log: impl Fn(&zbus::Error) + Send,
) -> zbus::Result<()> {
    // A plain proxy, not `fdo::ObjectManagerProxy`: that one cannot send a
    // call with flags. Building it says nothing on the bus.
    let object_manager: Proxy = Proxy::new(
        connection,
        UDISKS_SERVICE,
        UDISKS_PATH,
        "org.freedesktop.DBus.ObjectManager",
    )
    .await?;

    // Both rules are in place before the first read: a change made between
    // the two would otherwise be lost until the next one.
    //
    // The service getting or losing its owner (stopped, started, restarted).
    // `arg(0, ..)` leaves out every other name on the bus.
    let owner = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BUS_SERVICE)?
        .path(BUS_PATH)?
        .interface(BUS_SERVICE)?
        .member("NameOwnerChanged")?
        .arg(0, UDISKS_SERVICE)?
        .build();
    let owner =
        MessageStream::for_match_rule(owner, connection, Some(SIGNAL_QUEUE_CAPACITY)).await?;
    // Everything the service says: `InterfacesAdded` and `InterfacesRemoved`
    // (a device plugged in or pulled out) and `PropertiesChanged` (a
    // filesystem mounted or unmounted, a label changed). Which one it was
    // does not matter, since the whole tree is read again anyway.
    //
    // This rule comes last: it is the busy one, and nothing would empty its
    // queue while another subscription waited for the bus's answer.
    let own = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(UDISKS_SERVICE)?
        .path_namespace(UDISKS_PATH)?
        .build();
    let own = MessageStream::for_match_rule(own, connection, Some(SIGNAL_QUEUE_CAPACITY)).await?;
    // One stream of both, each item marked with whether it is about the owner.
    let mut signals = stream::select(
        owner.map(|signal| (true, signal)),
        own.map(|signal| (false, signal)),
    );

    let mut first = true;
    let mut failing = false;
    loop {
        // Teaching note (why the signals are read *while* the reply is
        // awaited): the connection has a single task reading its socket, and
        // it stops when a subscriber's queue is full until there is room.
        // Waiting for the reply alone, with a full queue ahead of it, would
        // wait for ever. `future::select` runs both and hands back whichever
        // finishes first; `read.as_mut()` lends the pinned call to it, so
        // the same call goes on after a signal.
        let mut changed = false;
        let mut owner_changed = false;
        let reply = {
            let flags = if first {
                Default::default()
            } else {
                MethodFlags::NoAutoStart.into()
            };
            let mut read = pin!(object_manager.call_with_flags::<_, _, ManagedObjects>(
                "GetManagedObjects",
                flags,
                &(),
            ));
            loop {
                match future::select(read.as_mut(), signals.next()).await {
                    Either::Left((reply, _)) => break reply,
                    Either::Right((signal, _)) => {
                        owner_changed |= received(signal)?;
                        changed = true;
                    }
                }
            }
        };

        // The list to show now, if the reply says anything about it.
        let current = match reply {
            // `None` is only for a call that asked for no reply.
            Ok(objects) => {
                failing = false;
                objects.map(|objects| snapshot(&objects))
            }
            // An error reply, from the service or from the bus about it.
            // Anything else means the connection itself is broken.
            Err(err @ zbus::Error::MethodError(..)) if !first => {
                if !failing {
                    log(&err);
                    failing = true;
                }
                // The signals that came with a failure are no reason to ask
                // again: a service that signals and fails would be asked
                // round and round. A new owner is one.
                changed = owner_changed;
                is_gone(&err).then(Vec::new)
            }
            Err(err) => return Err(err),
        };

        // Plenty of signals change nothing in this list (the progress of a
        // job, say), so only a different list is sent.
        if let Some(current) = current
            && (first || *last_sent != current)
        {
            if sender.send(current.clone()).await.is_err() {
                return Ok(());
            }
            *last_sent = current;
        }
        first = false;

        // One read answers all the signals that are already waiting.
        while let Some(signal) = signals.next().now_or_never() {
            let about_owner = received(signal)?;
            // After a failure, as above, only a new owner counts.
            changed |= about_owner || !failing;
        }
        // A signal that came since the read began may be newer than the
        // reply, so read again at once; otherwise wait for one.
        if !changed {
            received(signals.next().await)?;
        }
    }
}

/// Whether an error reply says that nobody owns the service's name.
fn is_gone(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, ..) if matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        )
    )
}

/// One item of the signal stream → whether it is about the service's owner.
/// An error, or the end of the stream, means the bus connection is gone.
fn received(signal: Option<(bool, zbus::Result<zbus::Message>)>) -> zbus::Result<bool> {
    match signal {
        Some((about_owner, signal)) => signal.map(|_| about_owner),
        None => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()),
    }
}

/// One object's interfaces, as `GetManagedObjects` hands them back —
/// mirrors `bluetooth.rs`'s identical local alias.
type Interfaces = HashMap<OwnedInterfaceName, HashMap<String, OwnedValue>>;

/// UDisks' whole object tree → the mount list the sidebar renders. A pure
/// function of its argument (no connection, no `await`) — the unit tests
/// below build fixture trees by hand, the same technique
/// `bluetooth.rs::snapshot`'s tests use.
fn snapshot(objects: &ManagedObjects) -> Vec<Mount> {
    let mut mounts: Vec<Mount> = objects
        .values()
        .filter_map(|interfaces| mount_from_object(objects, interfaces))
        .collect();
    // Alphabetical by label, then by mount point: object-path order (a
    // `HashMap`'s own iteration order, randomized per process) would
    // reshuffle the sidebar for no reason and defeat the worker's dedupe by
    // making two rebuilds of the same tree compare unequal.
    mounts.sort_by(|a, b| (&a.label, &a.mount_point).cmp(&(&b.label, &b.mount_point)));
    // A filesystem that spans two devices is reported by each of them.
    mounts.dedup_by(|a, b| a.mount_point == b.mount_point);
    mounts
}

/// One managed object → a [`Mount`], or `None` when it isn't a mounted
/// filesystem udisks-hosted objects the sidebar should show at all.
fn mount_from_object(objects: &ManagedObjects, interfaces: &Interfaces) -> Option<Mount> {
    let filesystem_props = interface(interfaces, FILESYSTEM_INTERFACE)?;
    let mount_points = mount_points(filesystem_props);
    // The disk the system runs from, under all its names.
    if mount_points.iter().any(|point| point == Path::new("/")) {
        return None;
    }
    let mount_point = mount_points.into_iter().find(|point| is_listed(point))?;

    let block_props = interface(interfaces, BLOCK_INTERFACE);

    // Objects udisks itself flags as not-for-end-users (loop devices, the
    // EFI partition, …) — the same `HintIgnore` signal GNOME/
    // Nautilus honors to keep this exact kind of clutter out of a places
    // sidebar.
    if block_props
        .and_then(|properties| property_bool(properties, "HintIgnore"))
        .unwrap_or(false)
    {
        return None;
    }

    let label = block_props
        .and_then(|properties| property_str(properties, "IdLabel"))
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback_label(&mount_point));

    // The opened inside of an encrypted device has no drive of its own: ask
    // the device it was opened from.
    let removable = block_props
        .and_then(|properties| {
            drive(objects, properties).or_else(|| {
                let backing = property_object_path(properties, "CryptoBackingDevice")?;
                let backing = interface(objects.get(&*backing)?, BLOCK_INTERFACE)?;
                drive(objects, backing)
            })
        })
        .and_then(|drive_properties| property_bool(drive_properties, "Removable"))
        .unwrap_or(false);

    Some(Mount {
        label,
        mount_point,
        removable,
    })
}

/// The properties of the drive a block device is on. `Block.Drive` is `/`,
/// which names no object here, for a device without one.
fn drive<'a>(
    objects: &'a ManagedObjects,
    block_props: &HashMap<String, OwnedValue>,
) -> Option<&'a HashMap<String, OwnedValue>> {
    let path = property_object_path(block_props, "Drive")?;
    interface(objects.get(&*path)?, DRIVE_INTERFACE)
}

/// Whether a filesystem mounted at `mount_point` is a drive to a person, as
/// against a part of the system: see the module docs.
fn is_listed(mount_point: &Path) -> bool {
    // `Path::starts_with` compares whole components, so `/optical` is not
    // below `/opt`.
    let below = |directory: &&str| mount_point.starts_with(directory);
    if DRIVE_DIRECTORIES.iter().any(below) {
        return true;
    }
    mount_point != Path::new("/home")
        && !SYSTEM_DIRECTORIES.iter().any(below)
        // Hidden directories: snapshots and the like.
        && !mount_point
            .components()
            .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
}

/// A mount point's own last path segment, for filesystems that report no
/// `IdLabel` (common for e.g. Btrfs subvolumes mounted by UUID). Falls
/// back to the whole mount point only in the degenerate case of a root-
/// level mount (`/mnt`, unlikely but not impossible).
fn fallback_label(mount_point: &std::path::Path) -> String {
    mount_point
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| mount_point.to_string_lossy().into_owned())
}

/// One interface's property map out of an object's interface map, by
/// name — identical technique to `bluetooth.rs::interface` (a linear scan
/// rather than a `HashMap::get`, since the keys are `OwnedInterfaceName`
/// and an object here has under a dozen interfaces).
fn interface<'a>(
    interfaces: &'a Interfaces,
    name: &str,
) -> Option<&'a HashMap<String, OwnedValue>> {
    interfaces
        .iter()
        .find(|(interface_name, _)| interface_name.as_str() == name)
        .map(|(_, properties)| properties)
}

fn property_bool(properties: &HashMap<String, OwnedValue>, name: &str) -> Option<bool> {
    properties.get(name)?.downcast_ref::<bool>().ok()
}

fn property_str<'a>(properties: &'a HashMap<String, OwnedValue>, name: &str) -> Option<&'a str> {
    properties.get(name)?.downcast_ref::<&str>().ok()
}

/// `Block.Drive`'s value (D-Bus type `o`, an object path) → an owned copy,
/// so it can outlive the borrow of `properties` long enough to index back
/// into `objects` for the drive's own interfaces.
fn property_object_path(
    properties: &HashMap<String, OwnedValue>,
    name: &str,
) -> Option<zbus::zvariant::OwnedObjectPath> {
    properties
        .get(name)?
        .downcast_ref::<ObjectPath>()
        .ok()
        .map(zbus::zvariant::OwnedObjectPath::from)
}

/// `Filesystem.MountPoints`' value (D-Bus type `aay`: an array of
/// NUL-terminated byte-string paths) → the mount points as real `PathBuf`s.
/// Empty for a filesystem that is not mounted: udisks still lists its
/// `Filesystem` interface, with an empty array.
fn mount_points(properties: &HashMap<String, OwnedValue>) -> Vec<PathBuf> {
    let Some(outer) = properties
        .get("MountPoints")
        .and_then(|value| value.downcast_ref::<Array>().ok())
    else {
        return Vec::new();
    };
    outer.iter().filter_map(path_from_bytes).collect()
}

/// One NUL-terminated byte string → a path, without the NUL.
fn path_from_bytes(value: &Value) -> Option<PathBuf> {
    let inner: Array = value.downcast_ref::<Array>().ok()?;
    let mut bytes: Vec<u8> = Vec::<u8>::try_from(inner).ok()?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use zbus::zvariant::{OwnedObjectPath, Value};

    fn mount(label: &str, mount_point: &str, removable: bool) -> Mount {
        Mount {
            label: label.to_owned(),
            mount_point: PathBuf::from(mount_point),
            removable,
        }
    }

    // ── FakeMountsSource: the fake-driven add/remove contract ───────────

    #[tokio::test]
    async fn a_fake_source_streams_a_mount_appearing_then_disappearing() {
        let usb = mount("USB Drive", "/media/jordan/USB Drive", true);
        let source = FakeMountsSource::new(vec![vec![], vec![usb.clone()], vec![]]);

        let mut stream = source.watch();
        assert_eq!(stream.next().await, Some(vec![]));
        assert_eq!(stream.next().await, Some(vec![usb]));
        assert_eq!(stream.next().await, Some(vec![]));
        assert_eq!(stream.next().await, None);
    }

    #[tokio::test]
    async fn a_fake_source_with_no_scripted_snapshots_ends_immediately() {
        // The "no udisks on the bus" contract: an empty/ended stream, no
        // panic, no special-cased "absent" value.
        let source = FakeMountsSource::new(vec![]);
        assert_eq!(source.watch().next().await, None);
    }

    // ── `snapshot`: the D-Bus tree → mount-list mapping ──────────────────

    /// Builds one entry of a `GetManagedObjects` reply — same technique as
    /// `bluetooth.rs`'s test helper of the same shape.
    fn object(
        path: &str,
        interfaces: &[(&str, &[(&str, Value<'static>)])],
    ) -> (OwnedObjectPath, Interfaces) {
        let interfaces = interfaces
            .iter()
            .map(|(name, properties)| {
                let properties = properties
                    .iter()
                    .map(|(key, value)| {
                        (
                            (*key).to_string(),
                            OwnedValue::try_from(value.try_clone().expect("cloneable fixture"))
                                .expect("fixture value converts"),
                        )
                    })
                    .collect();
                (
                    OwnedInterfaceName::try_from(*name).expect("valid interface name"),
                    properties,
                )
            })
            .collect();
        (
            OwnedObjectPath::try_from(path).expect("valid object path"),
            interfaces,
        )
    }

    fn mount_points_value(path: &str) -> Value<'static> {
        let mut bytes = path.as_bytes().to_vec();
        bytes.push(0);
        Value::from(Array::from(vec![Value::from(Array::from(bytes))]))
    }

    #[test]
    fn a_mounted_labeled_filesystem_on_a_removable_drive_is_reported() {
        let objects = ManagedObjects::from_iter([
            object(
                "/org/freedesktop/UDisks2/drives/USB_Drive",
                &[(
                    "org.freedesktop.UDisks2.Drive",
                    &[("Removable", Value::from(true))],
                )],
            ),
            object(
                "/org/freedesktop/UDisks2/block_devices/sdb1",
                &[
                    (
                        "org.freedesktop.UDisks2.Block",
                        &[
                            ("IdLabel", Value::from("USB Drive")),
                            (
                                "Drive",
                                Value::from(
                                    ObjectPath::try_from(
                                        "/org/freedesktop/UDisks2/drives/USB_Drive",
                                    )
                                    .unwrap(),
                                ),
                            ),
                        ],
                    ),
                    (
                        "org.freedesktop.UDisks2.Filesystem",
                        &[("MountPoints", mount_points_value("/media/jordan/USB Drive"))],
                    ),
                ],
            ),
        ]);

        let mounts = snapshot(&objects);
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].label, "USB Drive");
        assert_eq!(
            mounts[0].mount_point,
            PathBuf::from("/media/jordan/USB Drive")
        );
        assert!(mounts[0].removable);
    }

    #[test]
    fn an_unmounted_filesystem_is_not_reported() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            &[(
                "org.freedesktop.UDisks2.Filesystem",
                &[("MountPoints", Value::from(Array::from(Vec::<Value>::new())))],
            )],
        )]);
        assert!(snapshot(&objects).is_empty());
    }

    #[test]
    fn a_non_filesystem_object_is_not_reported() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/drives/USB_Drive",
            &[(
                "org.freedesktop.UDisks2.Drive",
                &[("Removable", Value::from(true))],
            )],
        )]);
        assert!(snapshot(&objects).is_empty());
    }

    #[test]
    fn hint_ignore_hides_a_mounted_filesystem() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/block_devices/loop0",
            &[
                (
                    "org.freedesktop.UDisks2.Block",
                    &[("HintIgnore", Value::from(true))],
                ),
                (
                    "org.freedesktop.UDisks2.Filesystem",
                    &[("MountPoints", mount_points_value("/var/lib/snapd/snap"))],
                ),
            ],
        )]);
        assert!(snapshot(&objects).is_empty());
    }

    #[test]
    fn a_missing_label_falls_back_to_the_mount_point_basename() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/block_devices/sda1",
            &[(
                "org.freedesktop.UDisks2.Filesystem",
                &[("MountPoints", mount_points_value("/mnt/backup"))],
            )],
        )]);
        let mounts = snapshot(&objects);
        assert_eq!(mounts[0].label, "backup");
        // No Drive property at all: conservatively not removable.
        assert!(!mounts[0].removable);
    }

    #[test]
    fn an_internal_drive_is_not_removable() {
        let objects = ManagedObjects::from_iter([
            object(
                "/org/freedesktop/UDisks2/drives/Internal",
                &[(
                    "org.freedesktop.UDisks2.Drive",
                    &[("Removable", Value::from(false))],
                )],
            ),
            object(
                "/org/freedesktop/UDisks2/block_devices/nvme0n1p2",
                &[
                    (
                        "org.freedesktop.UDisks2.Block",
                        &[(
                            "Drive",
                            Value::from(
                                ObjectPath::try_from("/org/freedesktop/UDisks2/drives/Internal")
                                    .unwrap(),
                            ),
                        )],
                    ),
                    (
                        "org.freedesktop.UDisks2.Filesystem",
                        &[("MountPoints", mount_points_value("/data"))],
                    ),
                ],
            ),
        ]);
        assert!(!snapshot(&objects)[0].removable);
    }

    #[test]
    fn mounts_are_sorted_alphabetically_by_label() {
        let objects = ManagedObjects::from_iter([
            object(
                "/org/freedesktop/UDisks2/block_devices/sdb1",
                &[(
                    "org.freedesktop.UDisks2.Filesystem",
                    &[("MountPoints", mount_points_value("/media/zeta"))],
                )],
            ),
            object(
                "/org/freedesktop/UDisks2/block_devices/sdc1",
                &[(
                    "org.freedesktop.UDisks2.Filesystem",
                    &[("MountPoints", mount_points_value("/media/alpha"))],
                )],
            ),
        ]);
        let mounts = snapshot(&objects);
        let labels: Vec<&str> = mounts.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, vec!["alpha", "zeta"]);
    }

    #[test]
    fn an_empty_tree_yields_no_mounts() {
        assert!(snapshot(&ManagedObjects::new()).is_empty());
    }

    #[test]
    fn rebuilding_the_same_tree_produces_an_equal_snapshot() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            &[(
                "org.freedesktop.UDisks2.Filesystem",
                &[("MountPoints", mount_points_value("/media/usb"))],
            )],
        )]);
        assert_eq!(snapshot(&objects), snapshot(&objects));
    }

    // ── The feed against a fake UDisks2 on a private bus ─────────────────

    /// A `dbus-daemon` of the test's own, killed when dropped. Never the
    /// system or session bus of whoever runs the tests.
    struct PrivateBus {
        daemon: std::process::Child,
        /// Holds the configuration; removed when the bus is dropped.
        folder: TestDir,
        address: String,
    }

    impl PrivateBus {
        fn start() -> Self {
            use std::io::BufRead;

            let folder = TestDir::new("bus");
            // An abstract socket, named after the folder, which is new. A
            // socket file in that folder would not do: its path must fit in
            // about a hundred bytes, whatever `TMPDIR` is.
            let name = folder.file_name().unwrap_or_default().to_string_lossy();
            let config = folder.join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type><listen>unix:abstract={name}</listen>\
                     <auth>EXTERNAL</auth><policy context=\"default\">\
                     <allow send_destination=\"*\" eavesdrop=\"true\"/>\
                     <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>"
                ),
            )
            .expect("a bus configuration");
            let daemon = std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("dbus-daemon is installed");
            // Built before anything else can fail, so that the daemon is
            // stopped even then.
            let mut bus = PrivateBus {
                daemon,
                folder,
                address: String::new(),
            };
            let mut address = String::new();
            std::io::BufReader::new(bus.daemon.stdout.take().expect("a piped stdout"))
                .read_line(&mut address)
                .expect("the bus says its address");
            bus.address = address.trim().to_owned();
            bus
        }

        async fn connect(&self) -> Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .expect("a bus address")
                .build()
                .await
                .expect("a connection to the private bus")
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// The fake disk service: one filesystem per mount point, at the path
    /// where UDisks2 keeps its object manager.
    #[derive(Clone, Default)]
    struct FakeUdisks {
        mounted: Arc<Mutex<Vec<&'static str>>>,
        /// Mounted while the first reading is on its way: the reply still
        /// lacks it, and only a signal says so.
        mounted_during_first_read: Arc<Mutex<Option<&'static str>>>,
        /// Signals sent ahead of every reply.
        signals_per_read: usize,
        /// Readings are answered with an error while this is set, each after
        /// a signal of its own.
        failing: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
        /// Whether each reading allowed the bus to start the service.
        may_start: Arc<Mutex<Vec<bool>>>,
    }

    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl FakeUdisks {
        async fn get_managed_objects(
            &self,
            #[zbus(connection)] connection: &Connection,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::fdo::Result<ManagedObjects> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let no_start = zbus::message::Flags::NoAutoStart;
            self.may_start
                .lock()
                .expect("the fake's flags")
                .push(!header.primary().flags().contains(no_start));
            if self.failing.load(Ordering::SeqCst) {
                properties_changed(connection).await?;
                return Err(zbus::fdo::Error::Failed("not now".to_owned()));
            }
            let reply = self
                .mounted
                .lock()
                .expect("the fake's list")
                .iter()
                .enumerate()
                .map(|(number, mount_point)| {
                    object(
                        &format!("/org/freedesktop/UDisks2/block_devices/sd{number}"),
                        &[(
                            "org.freedesktop.UDisks2.Filesystem",
                            &[("MountPoints", mount_points_value(mount_point))],
                        )],
                    )
                })
                .collect();
            let late = self
                .mounted_during_first_read
                .lock()
                .expect("the fake's late mount")
                .take();
            if let Some(late) = late {
                self.mounted.lock().expect("the fake's list").push(late);
                properties_changed(connection).await?;
            }
            for _ in 0..self.signals_per_read {
                properties_changed(connection).await?;
            }
            Ok(reply)
        }
    }

    async fn properties_changed(connection: &Connection) -> zbus::Result<()> {
        connection
            .emit_signal(
                None::<()>,
                "/org/freedesktop/UDisks2/block_devices/sd0",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.freedesktop.UDisks2.Filesystem",
                    HashMap::<&str, Value>::new(),
                    Vec::<&str>::new(),
                ),
            )
            .await
    }

    async fn serve(bus: &PrivateBus, fake: FakeUdisks) -> Connection {
        zbus::connection::Builder::address(bus.address.as_str())
            .expect("a bus address")
            .serve_at("/org/freedesktop/UDisks2", fake)
            .expect("the fake's path")
            .name("org.freedesktop.UDisks2")
            .expect("the fake's name")
            .build()
            .await
            .expect("the fake disk service")
    }

    /// What a feed wrote to the log before it ended.
    type Log = Arc<Mutex<Vec<String>>>;

    /// The feed on the private bus, and the error it ends with.
    async fn start_feed(
        bus: &PrivateBus,
    ) -> (
        mpsc::Receiver<Vec<Mount>>,
        tokio::task::JoinHandle<Option<zbus::Error>>,
    ) {
        start_logged_feed(bus, Log::default()).await
    }

    async fn start_logged_feed(
        bus: &PrivateBus,
        log: Log,
    ) -> (
        mpsc::Receiver<Vec<Mount>>,
        tokio::task::JoinHandle<Option<zbus::Error>>,
    ) {
        let connection = bus.connect().await;
        let (mut sender, receiver) = mpsc::channel(MOUNTS_CHANNEL_CAPACITY);
        let task = tokio::spawn(async move {
            let log = move |err: &zbus::Error| log.lock().unwrap().push(err.to_string());
            feed(Ok(connection), &mut sender, log).await
        });
        (receiver, task)
    }

    /// The mount points of the next snapshot; `None` when the feed is over.
    async fn next_points(receiver: &mut mpsc::Receiver<Vec<Mount>>) -> Option<Vec<String>> {
        let snapshot = tokio::time::timeout(Duration::from_secs(10), receiver.next())
            .await
            .expect("the feed says something within ten seconds")?;
        Some(
            snapshot
                .iter()
                .map(|mount| mount.mount_point.display().to_string())
                .collect(),
        )
    }

    #[tokio::test]
    async fn the_feed_follows_a_drive_that_is_mounted_and_unmounted() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        let service = serve(&bus, fake.clone()).await;
        let (mut receiver, _task) = start_feed(&bus).await;
        assert_eq!(next_points(&mut receiver).await, Some(vec![]));

        fake.mounted.lock().unwrap().push("/run/media/u/STICK");
        properties_changed(&service).await.unwrap();
        assert_eq!(
            next_points(&mut receiver).await,
            Some(vec!["/run/media/u/STICK".to_owned()])
        );

        fake.mounted.lock().unwrap().clear();
        properties_changed(&service).await.unwrap();
        assert_eq!(next_points(&mut receiver).await, Some(vec![]));
    }

    #[tokio::test]
    async fn a_mount_made_during_the_first_reading_is_not_missed() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        *fake.mounted_during_first_read.lock().unwrap() = Some("/run/media/u/LATE");
        let _service = serve(&bus, fake).await;
        let (mut receiver, _task) = start_feed(&bus).await;

        assert_eq!(next_points(&mut receiver).await, Some(vec![]));
        assert_eq!(
            next_points(&mut receiver).await,
            Some(vec!["/run/media/u/LATE".to_owned()])
        );
    }

    /// The bus connection stops reading when a signal queue is full, replies
    /// included, so the feed has to empty the queue while it waits.
    #[tokio::test]
    async fn a_burst_of_signals_ahead_of_a_reply_does_not_hang_the_feed() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks {
            signals_per_read: 500,
            ..FakeUdisks::default()
        };
        fake.mounted.lock().unwrap().push("/run/media/u/STICK");
        let _service = serve(&bus, fake).await;
        let (mut receiver, _task) = start_feed(&bus).await;

        assert_eq!(
            next_points(&mut receiver).await,
            Some(vec!["/run/media/u/STICK".to_owned()])
        );
    }

    #[tokio::test]
    async fn without_a_disk_service_the_feed_ends_empty_with_an_error_to_log() {
        let bus = PrivateBus::start();
        let (mut receiver, task) = start_feed(&bus).await;

        assert_eq!(next_points(&mut receiver).await, None);
        let err = task.await.unwrap().expect("an error to log");
        assert!(err.to_string().contains("ServiceUnknown"), "{err}");
    }

    #[tokio::test]
    async fn a_feed_that_fails_takes_its_drives_back_and_says_so() {
        let mut bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        fake.mounted.lock().unwrap().push("/run/media/u/STICK");
        let _service = serve(&bus, fake).await;
        let (mut receiver, task) = start_feed(&bus).await;
        assert!(next_points(&mut receiver).await.is_some());

        bus.daemon.kill().unwrap();

        assert_eq!(next_points(&mut receiver).await, Some(vec![]));
        assert_eq!(next_points(&mut receiver).await, None);
        assert!(task.await.unwrap().is_some());
    }

    /// Waits until the fake has been asked `count` times, then a little
    /// longer, and says how often it was asked in all.
    async fn reads_after(fake: &FakeUdisks, count: usize) -> usize {
        for _ in 0..1000 {
            if fake.reads.load(Ordering::SeqCst) >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        fake.reads.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn drives_leave_with_a_stopped_service_and_return_with_it() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        fake.mounted.lock().unwrap().push("/run/media/u/STICK");
        let service = serve(&bus, fake.clone()).await;
        let log = Log::default();
        let (mut receiver, _task) = start_logged_feed(&bus, log.clone()).await;
        assert!(next_points(&mut receiver).await.is_some());

        service
            .release_name("org.freedesktop.UDisks2")
            .await
            .unwrap();
        assert_eq!(next_points(&mut receiver).await, Some(vec![]));

        // Back with another drive, and without a signal of its own about it.
        *fake.mounted.lock().unwrap() = vec!["/run/media/u/OTHER"];
        service
            .request_name("org.freedesktop.UDisks2")
            .await
            .unwrap();
        assert_eq!(
            next_points(&mut receiver).await,
            Some(vec!["/run/media/u/OTHER".to_owned()])
        );
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    /// A signal left over from a service that has been stopped must not have
    /// the bus start it again.
    #[tokio::test]
    async fn only_the_first_reading_may_start_the_service() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        let service = serve(&bus, fake.clone()).await;
        let (mut receiver, _task) = start_feed(&bus).await;
        assert!(next_points(&mut receiver).await.is_some());

        properties_changed(&service).await.unwrap();
        assert_eq!(reads_after(&fake, 2).await, 2);
        assert_eq!(*fake.may_start.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test]
    async fn an_error_reply_to_a_later_reading_does_not_end_the_feed() {
        let bus = PrivateBus::start();
        let fake = FakeUdisks::default();
        fake.mounted.lock().unwrap().push("/run/media/u/STICK");
        let service = serve(&bus, fake.clone()).await;
        let log = Log::default();
        let (mut receiver, _task) = start_logged_feed(&bus, log.clone()).await;
        assert!(next_points(&mut receiver).await.is_some());

        fake.failing.store(true, Ordering::SeqCst);
        fake.mounted.lock().unwrap().push("/run/media/u/TWO");
        properties_changed(&service).await.unwrap();
        // Asked once more and no more, though the failing service signals
        // during the reading: it is not asked round and round.
        assert_eq!(reads_after(&fake, 2).await, 2);
        properties_changed(&service).await.unwrap();
        assert_eq!(reads_after(&fake, 3).await, 3);
        assert_eq!(log.lock().unwrap().len(), 1, "one line for the failure");

        // The list was left as it was, and the next signal brings it up to
        // date.
        fake.failing.store(false, Ordering::SeqCst);
        properties_changed(&service).await.unwrap();
        assert_eq!(
            next_points(&mut receiver).await,
            Some(vec![
                "/run/media/u/STICK".to_owned(),
                "/run/media/u/TWO".to_owned()
            ])
        );
    }

    #[test]
    fn a_failing_test_leaves_no_bus_behind() {
        let mut left = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let bus = PrivateBus::start();
            left = Some((bus.daemon.id(), bus.folder.to_path_buf()));
            panic!("the test fails");
        }));
        assert!(result.is_err());
        let (daemon, folder) = left.expect("a bus was started");
        assert!(!folder.exists());
        assert!(!PathBuf::from(format!("/proc/{daemon}")).exists());
    }

    // ── Which mounted filesystems are listed ─────────────────────────────

    /// A filesystem mounted at `points`, in the form UDisks reports them.
    fn filesystem(path: &str, points: &[&str]) -> (OwnedObjectPath, Interfaces) {
        object(
            path,
            &[(
                "org.freedesktop.UDisks2.Filesystem",
                &[("MountPoints", all_mount_points_value(points))],
            )],
        )
    }

    fn all_mount_points_value(points: &[&str]) -> Value<'static> {
        let points: Vec<Vec<u8>> = points
            .iter()
            .map(|point| [point.as_bytes(), &[0]].concat())
            .collect();
        Value::from(points)
    }

    fn listed(points: &[&str]) -> Vec<PathBuf> {
        let objects = ManagedObjects::from_iter([filesystem(
            "/org/freedesktop/UDisks2/block_devices/sda1",
            points,
        )]);
        snapshot(&objects)
            .into_iter()
            .map(|mount| mount.mount_point)
            .collect()
    }

    #[test]
    fn the_disk_the_system_runs_from_is_not_listed_at_any_of_its_mount_points() {
        // A btrfs system disk as UDisks reports it: one filesystem, its
        // subvolumes as further mount points.
        assert!(listed(&["/", "/.snapshots", "/home", "/var/log"]).is_empty());
    }

    #[test]
    fn a_system_directory_on_a_disk_of_its_own_is_not_listed() {
        for point in [
            "/boot",
            "/boot/efi",
            "/efi",
            "/home",
            "/var",
            "/var/log",
            "/usr",
            "/opt",
            "/srv",
            "/tmp",
            "/root",
            "/nix",
            "/.snapshots",
        ] {
            assert!(listed(&[point]).is_empty(), "{point}");
        }
    }

    #[test]
    fn a_disk_mounted_elsewhere_is_listed() {
        for point in [
            "/run/media/u/STICK",
            "/media/u/.hidden",
            "/mnt/backup",
            "/data",
            "/home/u/Games",
        ] {
            assert_eq!(listed(&[point]), vec![PathBuf::from(point)], "{point}");
        }
    }

    #[test]
    fn a_drive_mounted_at_two_places_is_listed_once_where_a_person_would_look() {
        assert_eq!(
            listed(&["/var/lib/thing", "/run/media/u/STICK", "/srv/share"]),
            vec![PathBuf::from("/run/media/u/STICK")]
        );
    }

    #[test]
    fn a_mount_point_keeps_bytes_that_are_not_utf8() {
        let objects = ManagedObjects::from_iter([object(
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            &[(
                "org.freedesktop.UDisks2.Filesystem",
                &[("MountPoints", Value::from(vec![b"/media/\xff\0".to_vec()]))],
            )],
        )]);
        assert_eq!(
            snapshot(&objects)[0].mount_point,
            PathBuf::from(OsString::from_vec(b"/media/\xff".to_vec()))
        );
    }

    #[test]
    fn the_opened_inside_of_an_encrypted_stick_is_removable() {
        let path = |path| Value::from(ObjectPath::try_from(path).unwrap());
        let objects = ManagedObjects::from_iter([
            object(
                "/org/freedesktop/UDisks2/drives/Stick",
                &[(
                    "org.freedesktop.UDisks2.Drive",
                    &[("Removable", Value::from(true))],
                )],
            ),
            object(
                "/org/freedesktop/UDisks2/block_devices/sdb1",
                &[(
                    "org.freedesktop.UDisks2.Block",
                    &[("Drive", path("/org/freedesktop/UDisks2/drives/Stick"))],
                )],
            ),
            object(
                "/org/freedesktop/UDisks2/block_devices/dm_2d2",
                &[
                    (
                        "org.freedesktop.UDisks2.Block",
                        &[
                            ("IdLabel", Value::from("Secret")),
                            ("Drive", path("/")),
                            (
                                "CryptoBackingDevice",
                                path("/org/freedesktop/UDisks2/block_devices/sdb1"),
                            ),
                        ],
                    ),
                    (
                        "org.freedesktop.UDisks2.Filesystem",
                        &[("MountPoints", mount_points_value("/run/media/u/Secret"))],
                    ),
                ],
            ),
        ]);
        let mounts = snapshot(&objects);
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].label, "Secret");
        assert!(mounts[0].removable);
    }

    #[test]
    fn two_drives_with_one_label_keep_their_order() {
        let points = |objects| {
            snapshot(&objects)
                .into_iter()
                .map(|mount| mount.mount_point)
                .collect::<Vec<_>>()
        };
        // A new map each time: each one iterates in an order of its own.
        for _ in 0..32 {
            let objects = ManagedObjects::from_iter([
                filesystem("/org/freedesktop/UDisks2/block_devices/sdc1", &["/mnt/b/x"]),
                filesystem("/org/freedesktop/UDisks2/block_devices/sdb1", &["/mnt/a/x"]),
            ]);
            assert_eq!(
                points(objects),
                vec![PathBuf::from("/mnt/a/x"), PathBuf::from("/mnt/b/x")]
            );
        }
    }

    #[test]
    fn a_filesystem_on_two_devices_is_listed_once() {
        let objects = ManagedObjects::from_iter([
            filesystem("/org/freedesktop/UDisks2/block_devices/sdb", &["/mnt/pool"]),
            filesystem("/org/freedesktop/UDisks2/block_devices/sdc", &["/mnt/pool"]),
        ]);
        assert_eq!(snapshot(&objects).len(), 1);
    }
}
