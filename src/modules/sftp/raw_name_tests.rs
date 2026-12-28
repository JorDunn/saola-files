//! Names that aren't UTF-8, on a server that keeps names as bytes.
//!
//! russh-sftp's own server carries names as `String`, like its client, so it
//! can neither send nor see the bytes this is about. [`serve`] speaks just
//! enough of the protocol itself, and changes files under exactly the bytes
//! it is sent.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use futures::StreamExt;
use tokio::io::DuplexStream;

use super::*;
use crate::core::fs::bulk_rename;
use crate::core::fs::ops::{self, OpEvent, OpIdSource, OpKind, OpRequest};
use crate::modules::local::LocalBackend;

#[derive(Debug, Clone, PartialEq)]
enum Node {
    File(Vec<u8>),
    Folder,
    /// A folder that can be listed but not entered (mode 0444). OpenSSH
    /// then lists nothing, without an error, and refuses to look inside.
    Shut,
    /// Like [`Node::Shut`], but the server answers a look inside with a
    /// plain failure, so nothing says why the listing is empty.
    Mute,
}

/// What the server holds, by the exact bytes of the path.
type Tree = BTreeMap<Vec<u8>, Node>;

/// Two names that both read as `a�.txt`.
const FIRST: &[u8] = b"/d/a\xe9.txt";
const SECOND: &[u8] = b"/d/a\xff.txt";
/// What a lossy name would really hit.
const DECOY: &str = "/d/a\u{fffd}.txt";

fn file(contents: &str) -> Node {
    Node::File(contents.as_bytes().to_vec())
}

fn tree(nodes: &[(&[u8], Node)]) -> Tree {
    nodes
        .iter()
        .map(|(path, node)| (path.to_vec(), node.clone()))
        .collect()
}

/// `/d` with [`FIRST`], [`SECOND`] and one ordinary file.
fn two_alike() -> Tree {
    tree(&[
        (b"/d", Node::Folder),
        (FIRST, file("first")),
        (SECOND, file("second")),
        (b"/d/plain.txt", file("plain")),
        (b"/out", Node::Folder),
    ])
}

/// The fields of a request, read from the front.
struct Fields(Vec<u8>);

impl Fields {
    fn take(&mut self, count: usize) -> Vec<u8> {
        self.0.drain(..count).collect()
    }

    fn u32(&mut self) -> u32 {
        u32::from_be_bytes(self.take(4).try_into().unwrap())
    }

    fn u64(&mut self) -> u64 {
        u64::from_be_bytes(self.take(8).try_into().unwrap())
    }

    fn string(&mut self) -> Vec<u8> {
        let length = self.u32() as usize;
        self.take(length)
    }
}

fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

fn put_attrs(out: &mut Vec<u8>, node: &Node) {
    let (size, mode): (u64, u32) = match node {
        Node::File(contents) => (contents.len() as u64, 0o100_644),
        Node::Folder => (0, 0o040_755),
        Node::Shut | Node::Mute => (0, 0o040_444),
    };
    // Size (1) and permissions (4) are present.
    out.extend(5u32.to_be_bytes());
    out.extend(size.to_be_bytes());
    out.extend(mode.to_be_bytes());
}

const OK: u32 = 0;
const EOF: u32 = 1;
const NO_SUCH_FILE: u32 = 2;
const DENIED: u32 = 3;
const FAILURE: u32 = 4;

/// Where `/d/leads-astray` really is.
const ASTRAY: &[u8] = b"/d/a\xe9";

/// The reply to one request: its type and what follows the id.
fn answer(kind: u8, mut asked: Fields, tree: &mut Tree, listed: &mut bool) -> (u8, Vec<u8>) {
    let status = |code: u32| {
        let mut out = code.to_be_bytes().to_vec();
        put_string(&mut out, b"");
        put_string(&mut out, b"");
        (101, out)
    };
    let is_inside = |path: &[u8], folder: &[u8]| {
        path.strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with(b"/"))
    };
    let first = asked.string();
    let behind = |shut: Node| {
        tree.iter()
            .any(|(path, node)| *node == shut && is_inside(&first, path))
    };
    if matches!(kind, 7 | 17) {
        if behind(Node::Shut) {
            return status(DENIED);
        }
        if behind(Node::Mute) {
            return status(FAILURE);
        }
    }
    // A look at "." inside a folder is a look at the folder.
    let first = match first.strip_suffix(b"/.") {
        Some(folder) if matches!(kind, 7 | 17) => folder.to_vec(),
        _ => first,
    };
    match kind {
        // open
        3 => {
            let flags = asked.u32();
            let creates = flags & 8 != 0;
            match tree.get(&first) {
                Some(_) if flags & 0x20 != 0 => return status(FAILURE),
                None if !creates => return status(NO_SUCH_FILE),
                _ => {}
            }
            if creates {
                tree.insert(first.clone(), Node::File(Vec::new()));
            }
            // The crate reads handles as text too, so not the raw path.
            let handle: String = first.iter().map(|byte| format!("{byte:02x}")).collect();
            let mut out = Vec::new();
            put_string(&mut out, handle.as_bytes());
            (102, out)
        }
        4 => status(OK),
        // read, write
        5 | 6 => {
            let hex = String::from_utf8(first).unwrap();
            let path: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            let offset = asked.u64() as usize;
            let Some(Node::File(contents)) = tree.get_mut(&path) else {
                return status(FAILURE);
            };
            if kind == 6 {
                contents.truncate(offset);
                contents.extend(asked.string());
                return status(OK);
            }
            if offset >= contents.len() {
                return status(EOF);
            }
            let mut out = Vec::new();
            put_string(&mut out, &contents[offset..]);
            (103, out)
        }
        // lstat, stat
        7 | 17 => match tree.get(&first) {
            Some(node) => {
                let mut out = Vec::new();
                put_attrs(&mut out, node);
                (105, out)
            }
            None => status(NO_SUCH_FILE),
        },
        // setstat
        9 => status(if tree.contains_key(&first) {
            OK
        } else {
            NO_SUCH_FILE
        }),
        // opendir
        11 => {
            if !matches!(
                tree.get(&first),
                Some(Node::Folder | Node::Shut | Node::Mute)
            ) {
                return status(NO_SUCH_FILE);
            }
            *listed = false;
            let mut out = Vec::new();
            put_string(&mut out, &first);
            (102, out)
        }
        // readdir: everything at once, then the end
        12 => {
            if std::mem::replace(listed, true)
                || matches!(tree.get(&first), Some(Node::Shut | Node::Mute))
            {
                return status(EOF);
            }
            let children: Vec<_> = tree
                .iter()
                .filter(|(path, _)| is_inside(path, &first))
                .map(|(path, node)| (&path[first.len() + 1..], node))
                .filter(|(name, _)| !name.contains(&b'/'))
                .collect();
            let mut out = (children.len() as u32).to_be_bytes().to_vec();
            for (name, node) in children {
                put_string(&mut out, name);
                put_string(&mut out, b"");
                put_attrs(&mut out, node);
            }
            (104, out)
        }
        // remove, rmdir
        13 | 15 => {
            if tree.keys().any(|path| is_inside(path, &first)) {
                return status(FAILURE);
            }
            status(match tree.remove(&first) {
                Some(_) => OK,
                None => NO_SUCH_FILE,
            })
        }
        14 => {
            tree.insert(first, Node::Folder);
            status(OK)
        }
        // realpath
        16 => {
            let real: &[u8] = if first == b"/d/leads-astray" {
                ASTRAY
            } else {
                &first
            };
            let mut out = 1u32.to_be_bytes().to_vec();
            put_string(&mut out, real);
            put_string(&mut out, b"");
            out.extend(0u32.to_be_bytes());
            (104, out)
        }
        // rename, with everything inside
        18 => {
            let to = asked.string();
            if tree.contains_key(&to) || !tree.contains_key(&first) {
                return status(FAILURE);
            }
            let moved: Vec<_> = tree
                .keys()
                .filter(|path| **path == first || is_inside(path, &first))
                .cloned()
                .collect();
            for path in moved {
                let node = tree.remove(&path).unwrap();
                tree.insert([&to, &path[first.len()..]].concat(), node);
            }
            status(OK)
        }
        // symlink: the target comes first, as for OpenSSH
        20 => {
            tree.insert(asked.string(), Node::File(first));
            status(OK)
        }
        other => panic!("request {other} isn't served here"),
    }
}

async fn serve(mut stream: DuplexStream, tree: Arc<Mutex<Tree>>) {
    let mut listed = false;
    while let Ok(length) = stream.read_u32().await {
        let mut packet = vec![0; length as usize];
        stream.read_exact(&mut packet).await.unwrap();
        let mut asked = Fields(packet);
        let kind = asked.take(1)[0];
        let id = asked.take(4);
        let (kind, body) = if kind == 1 {
            // init: what stands where the id is, is the version
            (2, Vec::new())
        } else {
            answer(kind, asked, &mut lock_mutex(&tree), &mut listed)
        };
        let reply = [&[kind][..], &id, &body].concat();
        stream.write_u32(reply.len() as u32).await.unwrap();
        stream.write_all(&reply).await.unwrap();
    }
}

struct Server {
    backend: SftpBackend,
    tree: Arc<Mutex<Tree>>,
}

impl Server {
    async fn holding(tree: Tree) -> Self {
        let tree = Arc::new(Mutex::new(tree));
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(theirs, tree.clone()));
        let backend = SftpBackend {
            _session: Arc::new(()),
            sftp: Arc::new(SftpSession::new(ours).await.unwrap()),
            statfs: true,
        };
        Server { backend, tree }
    }

    fn now(&self) -> Tree {
        lock_mutex(&self.tree).clone()
    }

    /// Runs an operation as the app does and returns what it couldn't do.
    async fn run(
        &self,
        kind: OpKind,
        sources: Vec<Location>,
        into: Location,
    ) -> Vec<(Location, VfsError)> {
        let id = OpIdSource::default().alloc();
        let request = if kind == OpKind::Delete {
            OpRequest::removal(id, kind, sources)
        } else {
            OpRequest::new(id, kind, sources, into)
        };
        let backend = self.backend.clone();
        let mut events = ops::run_with(&request, move |location| {
            Some(if location.is_local() {
                Box::new(LocalBackend::new()) as Box<dyn Backend>
            } else {
                Box::new(backend.clone())
            })
        });
        while let Some(event) = events.next().await {
            match event {
                OpEvent::Finished { errors, .. } => return errors,
                OpEvent::Conflict { .. } => panic!("nothing here has a taken name"),
                _ => {}
            }
        }
        panic!("the operation never finished");
    }
}

fn at(path: impl AsRef<OsStr>) -> Location {
    Location {
        scheme: SCHEME.to_owned(),
        authority: Some("host".to_owned()),
        path: PathBuf::from(path.as_ref()),
    }
}

fn raw(path: &[u8]) -> Location {
    at(OsStr::from_bytes(path))
}

fn refused() -> VfsError {
    VfsError::Other {
        message: tr!("sftp-name-not-exact"),
    }
}

/// A folder on this computer, gone again when the test ends.
struct LocalDir(PathBuf);

impl LocalDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("skidbladnir-raw-{label}-{}-{nanos}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir).unwrap();
        LocalDir(dir)
    }

    fn names(&self) -> Vec<OsString> {
        let entries = std::fs::read_dir(&self.0).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect()
    }
}

impl Drop for LocalDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn names_that_read_the_same_are_two_rows_with_two_names() {
    let server = Server::holding(two_alike()).await;
    let names = || async {
        let listed = server.backend.list(&at("/d")).await.unwrap();
        let mut names: Vec<_> = listed.into_iter().map(|entry| entry.name).collect();
        names.sort();
        names
    };
    let once = names().await;
    let shown: Vec<_> = once.iter().map(|name| name.to_string_lossy()).collect();
    assert_eq!(shown, ["a\u{fffd}.txt", "a\u{fffd}.txt", "plain.txt"]);
    assert_ne!(once[0], once[1], "a selection knows a row by its name");
    assert_eq!(names().await, once, "a refresh keeps the selection");
    for name in &once[..2] {
        assert_eq!(wire_path(&at("/d").join(name)), Err(refused()));
    }
}

#[test]
fn every_repeat_gets_its_own_name_until_they_run_out() {
    let text = "\u{fffd}-\u{fffd}";
    let mut name_of = listed_names();
    let names: Vec<_> = (0..200).map(|_| name_of(text.to_owned())).collect();
    assert!(names.iter().all(|name| name.to_string_lossy() == text));
    let different: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(different.len(), 1 + 2 * 64);
    assert_eq!(name_of("plain".to_owned()), "plain");
    assert_eq!(name_of("plain".to_owned()), "plain");
}

/// Every call of the backend that names something, against a server that
/// also holds the name the crate would have sent.
#[tokio::test]
async fn no_call_reaches_the_server_with_a_changed_name() {
    let mut before = two_alike();
    before.insert(DECOY.as_bytes().to_vec(), file("decoy"));
    before.insert("/d\u{fffd}".into(), Node::Folder);
    before.insert("/d\u{fffd}/x".into(), file("inside a decoy"));
    let server = Server::holding(before.clone()).await;
    let backend = &server.backend;
    let good = at("/d/plain.txt");
    for bad in [raw(FIRST), at(DECOY), raw(b"/d\xff/x")] {
        let no = refused();
        assert_eq!(backend.list(&bad).await.unwrap_err(), no);
        assert_eq!(backend.metadata(&bad).await.unwrap_err(), no);
        assert_eq!(backend.read(&bad).await.err().unwrap(), no);
        assert_eq!(backend.write(&bad).await.err().unwrap(), no);
        let new = WriteOptions {
            create_new: true,
            ..WriteOptions::default()
        };
        assert_eq!(backend.write_with(&bad, new).await.err().unwrap(), no);
        assert_eq!(backend.mkdir(&bad).await.unwrap_err(), no);
        assert_eq!(backend.remove(&bad).await.unwrap_err(), no);
        assert_eq!(backend.set_permissions(&bad, 0).await.unwrap_err(), no);
        assert_eq!(backend.set_times(&bad, None, None).await.unwrap_err(), no);
        assert_eq!(backend.statfs(&bad).await.unwrap_err(), no);
        assert_eq!(backend.same_file(&bad, &bad).await.unwrap_err(), no);
        let link = at("/d/link");
        assert_eq!(backend.symlink(&bad.path, &link).await.unwrap_err(), no);
        assert_eq!(backend.symlink(&good.path, &bad).await.unwrap_err(), no);
        let free = at("/d/free");
        for (from, to) in [(&bad, &free), (&good, &bad)] {
            assert_eq!(backend.rename(from, to).await.unwrap_err(), no);
            assert_eq!(backend.rename_noreplace(from, to).await.unwrap_err(), no);
            assert_eq!(backend.same_file(from, to).await.unwrap_err(), no);
            assert_eq!(backend.is_inside(from, to).await.unwrap_err(), no);
        }
    }
    assert_eq!(server.now(), before);
}

#[tokio::test]
async fn a_real_path_that_is_not_exact_is_not_compared() {
    let server = Server::holding(two_alike()).await;
    let (link, plain) = (at("/d/leads-astray"), at("/d/plain.txt"));
    let same = server.backend.same_file(&link, &plain).await;
    assert_eq!(same, Err(refused()));
    let inside = server.backend.is_inside(&link, &at("/d")).await;
    assert_eq!(inside, Err(refused()));
}

#[tokio::test]
async fn operations_on_such_an_item_are_refused_and_leave_the_other_file_alone() {
    // One raw name, and a real file with the name it would be changed to.
    let mut before = two_alike();
    before.remove(SECOND);
    before.insert(DECOY.as_bytes().to_vec(), file("decoy"));
    let server = Server::holding(before.clone()).await;
    let here = LocalDir::new("ops");
    let listed = server.backend.list(&at("/d")).await.unwrap();
    let rows: Vec<_> = listed
        .iter()
        .filter(|entry| entry.display_name().starts_with("a\u{fffd}"))
        .map(|entry| at("/d").join(&entry.name))
        .collect();
    assert_eq!(rows.len(), 2);
    for (kind, into) in [
        (OpKind::Delete, at("/out")),
        (OpKind::Copy, at("/out")),
        (OpKind::Move, at("/out")),
        (OpKind::Copy, Location::local(&here.0)),
        (OpKind::Move, Location::local(&here.0)),
    ] {
        let expected: Vec<_> = rows.iter().map(|row| (row.clone(), refused())).collect();
        let errors = server.run(kind, rows.clone(), into).await;
        assert_eq!(errors, expected, "{kind:?}");
        assert_eq!(server.now(), before, "{kind:?}");
        assert!(here.names().is_empty(), "{kind:?}");
    }
}

#[tokio::test]
async fn a_folder_that_holds_such_an_item_is_never_treated_as_complete() {
    let left: &[(&[u8], Node)] = &[
        (b"/d", Node::Folder),
        (FIRST, file("first")),
        (SECOND, file("second")),
        (b"/out", Node::Folder),
    ];
    let here = LocalDir::new("folder");
    for kind in [OpKind::Delete, OpKind::Move] {
        let server = Server::holding(two_alike()).await;
        let into = Location::local(&here.0);
        let errors = server.run(kind, vec![at("/d")], into).await;
        let unread = errors.iter().filter(|(_, err)| *err == refused()).count();
        assert_eq!(unread, 2, "{kind:?}: {errors:?}");
        assert_eq!(server.now(), tree(left), "{kind:?}");
    }
    // Within the server the folder moves whole, under names that are exact.
    let server = Server::holding(two_alike()).await;
    let errors = server.run(OpKind::Move, vec![at("/d")], at("/out")).await;
    assert_eq!(errors, []);
    assert!(server.now().contains_key(&b"/out/d/a\xe9.txt"[..]));
    assert!(server.now().contains_key(&b"/out/d/a\xff.txt"[..]));
}

#[tokio::test]
async fn a_local_name_that_is_not_text_is_never_sent() {
    let here = LocalDir::new("upload");
    let source = here.0.join(OsStr::from_bytes(b"a\xe9.txt"));
    std::fs::write(&source, "local").unwrap();
    for kind in [OpKind::Copy, OpKind::Move] {
        let server = Server::holding(two_alike()).await;
        let sources = vec![Location::local(&source)];
        let errors = server.run(kind, sources, at("/out")).await;
        let words: Vec<_> = errors.into_iter().map(|(_, err)| err).collect();
        assert_eq!(words, [refused()], "{kind:?}");
        assert_eq!(server.now(), two_alike(), "{kind:?}");
        assert_eq!(std::fs::read(&source).unwrap(), b"local");
    }
    // An ordinary name still goes through.
    let plain = here.0.join("é.txt");
    std::fs::write(&plain, "local").unwrap();
    let server = Server::holding(two_alike()).await;
    let sources = vec![Location::local(&plain)];
    assert_eq!(server.run(OpKind::Copy, sources, at("/out")).await, []);
    assert_eq!(server.now()["/out/é.txt".as_bytes()], file("local"));
}

#[tokio::test]
async fn a_bulk_rename_and_its_undo_put_everything_back_when_one_is_refused() {
    let server = Server::holding(two_alike()).await;
    let listed = server.backend.list(&at("/d")).await.unwrap();
    let moves: Vec<_> = listed
        .iter()
        .enumerate()
        .map(|(n, entry)| (entry.name.clone(), OsString::from(format!("new-{n}"))))
        .rev()
        .collect();
    let report = bulk_rename::apply(&server.backend, &at("/d"), &moves).await;
    assert_eq!(report.failure.unwrap().error, refused());
    assert_eq!((report.moved, report.stuck), (vec![], vec![]));
    assert_eq!(server.now(), two_alike());

    // Undo towards a name that isn't exact.
    let back = [("plain.txt".into(), OsStr::from_bytes(b"b\xff").into())];
    let outcome = bulk_rename::undo(&server.backend, &at("/d"), &back, &Default::default()).await;
    assert!(outcome.error.is_some());
    assert_eq!(outcome.remaining, back);
    assert_eq!(server.now(), two_alike());
}

/// `wire_text` is the only way to the server: nothing else in the module may
/// turn a path into text, and every call takes its path from there.
#[test]
fn no_lossy_text_can_reach_the_server() {
    let source = include_str!("../sftp.rs");
    let code: Vec<&str> = source
        .split("\n#[cfg(test)]")
        .next()
        .unwrap()
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect();
    for lossy in ["to_string_lossy", "from_utf8_lossy", ".display()"] {
        let found: Vec<_> = code.iter().filter(|line| line.contains(lossy)).collect();
        assert!(found.is_empty(), "{lossy}: {found:?}");
    }
    let to_text = code.iter().filter(|line| line.contains(".to_str()"));
    assert_eq!(to_text.count(), 1, "only `wire_text` reads a path as text");
}

/// A name that would be joined onto a path as something else is not listed,
/// and whoever counts the folder has to hear of that.
#[tokio::test]
async fn a_listing_says_that_it_left_an_item_out() {
    let mut tree = Tree::new();
    tree.insert(b"/d".to_vec(), Node::Folder);
    tree.insert(b"/d/kept".to_vec(), file("kept"));
    let server = Server::holding(tree.clone()).await;
    let (_, left_out) = server.backend.list_reporting_gaps(&at("/d")).await.unwrap();
    assert!(!left_out);

    // An item whose name is empty.
    tree.insert(b"/d/".to_vec(), file("nameless"));
    let server = Server::holding(tree).await;
    let (listed, left_out) = server.backend.list_reporting_gaps(&at("/d")).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(left_out);
}

/// `/d` with a folder that can't be entered, between two files.
fn with_a_shut_folder() -> Tree {
    tree(&[
        (b"/d", Node::Folder),
        (b"/d/a.txt", file("a")),
        (b"/d/shut", Node::Shut),
        (b"/d/shut/x", file("x")),
        (b"/d/z.txt", file("z")),
        (b"/empty", Node::Folder),
        (b"/out", Node::Folder),
    ])
}

#[tokio::test]
async fn a_server_folder_that_cannot_be_entered_is_not_taken_for_an_empty_one() {
    let server = Server::holding(with_a_shut_folder()).await;
    let backend = &server.backend;
    let listing = backend.list_reporting_gaps(&at("/d/shut")).await;
    assert_eq!(listing.unwrap(), (Vec::new(), true));
    let listing = backend.list_reporting_gaps(&at("/empty")).await;
    assert_eq!(listing.unwrap(), (Vec::new(), false));
    assert!(!backend.list_reporting_gaps(&at("/d")).await.unwrap().1);
}

#[tokio::test]
async fn work_on_a_server_folder_names_what_was_left_out_and_keeps_it() {
    let here = LocalDir::new("shut");
    let into = Location::local(&here.0);
    for (kind, message) in [
        (OpKind::Copy, tr!("items-left-out-copy")),
        (OpKind::Move, tr!("items-left-out-move")),
        (OpKind::Delete, tr!("items-left-out-delete")),
    ] {
        let server = Server::holding(with_a_shut_folder()).await;
        let _ = std::fs::remove_dir_all(here.0.join("d"));
        let errors = server.run(kind, vec![at("/d")], into.clone()).await;
        assert_eq!(
            errors,
            [(at("/d/shut"), VfsError::Other { message })],
            "{kind:?}"
        );
        let now = server.now();
        assert!(now.contains_key(&b"/d/shut/x"[..]), "{kind:?}");
        // What is outside that folder is moved and deleted as ever.
        let gone = kind != OpKind::Copy;
        assert_eq!(!now.contains_key(&b"/d/a.txt"[..]), gone, "{kind:?}");
        assert_eq!(here.0.join("d/a.txt").exists(), kind != OpKind::Delete);
    }
}

#[tokio::test]
async fn an_upload_of_a_folder_that_cannot_be_entered_says_so() {
    use std::os::unix::fs::PermissionsExt as _;
    let here = LocalDir::new("upload-shut");
    let shut = here.0.join("shut");
    std::fs::create_dir(&shut).unwrap();
    std::fs::write(shut.join("x"), "x").unwrap();
    let mode = |bits| {
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o444);
    let root = std::fs::metadata(shut.join("x")).is_ok(); // root may enter
    let server = Server::holding(two_alike()).await;

    let sources = vec![Location::local(&shut)];
    let errors = server.run(OpKind::Move, sources, at("/out")).await;
    // Before any assertion, so that a failure leaves nothing behind.
    mode(0o755);

    if !root {
        let message = tr!("items-left-out-move");
        assert_eq!(
            errors,
            [(Location::local(&shut), VfsError::Other { message })]
        );
        assert!(shut.join("x").exists());
        assert!(server.now().contains_key(&b"/out/shut"[..]));
    }
}

#[tokio::test]
async fn an_empty_server_folder_that_cannot_be_entered_can_still_be_deleted() {
    let server = Server::holding(tree(&[
        (b"/d", Node::Folder),
        (b"/d/shut", Node::Shut),
        (b"/out", Node::Folder),
    ]))
    .await;
    let errors = server.run(OpKind::Delete, vec![at("/d")], at("/out")).await;
    assert_eq!(errors, []);
    assert_eq!(server.now(), tree(&[(b"/out", Node::Folder)]));
}

#[tokio::test]
async fn a_look_inside_that_fails_is_not_taken_for_an_empty_folder() {
    let held = tree(&[
        (b"/d", Node::Folder),
        (b"/d/mute", Node::Mute),
        (b"/d/mute/x", file("x")),
        (b"/out", Node::Folder),
    ]);
    let here = LocalDir::new("mute");
    for (kind, message) in [
        (OpKind::Copy, tr!("items-left-out-copy")),
        (OpKind::Move, tr!("items-left-out-move")),
        (OpKind::Delete, tr!("items-left-out-delete")),
    ] {
        let server = Server::holding(held.clone()).await;
        let _ = std::fs::remove_dir_all(here.0.join("d"));
        let into = Location::local(&here.0);
        let errors = server.run(kind, vec![at("/d")], into).await;
        let left_out = (at("/d/mute"), VfsError::Other { message });
        assert_eq!(errors, [left_out], "{kind:?}");
        assert_eq!(server.now(), held, "{kind:?}");
    }
}
