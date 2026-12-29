//! The message catalogue: every user-visible string is an id looked up here,
//! never a literal at the call site. `core/` and `modules/` call it directly;
//! it depends on neither iced nor `ui/`.
//!
//! There is one catalogue for the library and the app, so that an id means the
//! same everywhere; the app's `tr!` is this one, re-exported. The library
//! needs nothing from the app to show its texts.
//!
//! English only for now (`i18n/en-US/files.ftl`, embedded in the binary).
//! The survey behind the choice of Fluent is in `docs/decisions/i18n.md`.
//!
//! # Using it
//!
//! ```ignore
//! use skidbladnir_explorer::tr;
//!
//! tr!("menu-copy");                                     // plain message
//! tr!("conflict-title", name = name.to_string_lossy()); // with arguments
//! tr!("items-count", count = n);                        // plural-aware count
//! tr_static!("menu-copy");                              // `&'static str`, see below
//! ```
//!
//! Ids must be string *literals* so the tests can find them: one test
//! checks every id used in the source exists in the catalogue, another
//! fails if a user-visible literal appears in the app's `src/ui/`,
//! `src/app/` or `src/core/`, or in the library's `ui/`, `core/` or
//! `modules/`.
//! Where an id has to live in a `static` table (the context menu), wrap it
//! in [`msg!`] — it returns the literal unchanged but marks it for the
//! tests — and resolve it later with [`lookup`].
//!
//! `midgard` widgets that take a `&'a str` label (`menu_row`,
//! `section_label`, `empty_state`) need a string that outlives the view;
//! use [`tr_static!`] for those. Everywhere else `tr!` (an owned `String`).
//!
//! # Filenames
//!
//! Filenames are never part of the catalogue. They stay `OsString`/`PathBuf`
//! until the view, and are passed as arguments after `to_string_lossy()`.
//!
//! # Totality
//!
//! Lookup never panics. A missing id renders as the id itself, so a typo is
//! visible on screen instead of fatal. A missing argument renders the way
//! Fluent renders it (the variable name in braces).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use fluent_bundle::FluentResource;
use fluent_bundle::concurrent::FluentBundle;
use unic_langid::LanguageIdentifier;

/// Named arguments for a message (`name = value` pairs). Re-exported so call
/// sites go through the [`tr!`] macro and never name the Fluent crate.
pub use fluent_bundle::FluentArgs as Args;

/// The English catalogue, compiled into the binary.
const EN_US: &str = include_str!("../../i18n/en-US/files.ftl");

// Teaching note: `OnceLock` is a cell that can be written exactly once and
// then read from any thread without locking. The bundle is built the first
// time anything asks for a string and lives for the rest of the process. The
// `concurrent` flavour of `FluentBundle` is the thread-safe one (its plural
// rule cache sits behind a `Mutex`), which a `static` requires.
static BUNDLE: OnceLock<FluentBundle<FluentResource>> = OnceLock::new();

fn bundle() -> &'static FluentBundle<FluentResource> {
    BUNDLE.get_or_init(|| build_bundle(EN_US))
}

/// Builds the en-US bundle from `source`. Separate from [`bundle`] so tests
/// can feed it a deliberately broken catalogue.
fn build_bundle(source: &str) -> FluentBundle<FluentResource> {
    // "en-US" always parses; the default identifier is the unreachable
    // fallback that keeps this path free of `unwrap`.
    let locale: LanguageIdentifier = "en-US".parse().unwrap_or_default();
    let mut bundle = FluentBundle::new_concurrent(vec![locale]);
    // Fluent wraps every interpolated argument in Unicode bidi isolation
    // marks (U+2068/U+2069) by default. English needs none, and they would
    // change the rendered text (and make it unequal to the old literals).
    bundle.set_use_isolating(false);
    // A parse error still yields a resource holding every entry that did
    // parse; use it rather than showing nothing. The catalogue test asserts
    // there are no errors, so this only matters if that test is skipped.
    let resource = match FluentResource::try_new(source.to_owned()) {
        Ok(resource) | Err((resource, _)) => resource,
    };
    // `add_resource` only errors on duplicate ids; the first definition wins.
    let _ = bundle.add_resource(resource);
    bundle
}

/// Looks up `id` and formats it with `args`. See the module docs for the
/// fallback behaviour; prefer the [`tr!`] macro at call sites.
pub fn lookup(id: &str, args: Option<&Args<'_>>) -> String {
    format_with(bundle(), id, args)
}

fn format_with(bundle: &FluentBundle<FluentResource>, id: &str, args: Option<&Args<'_>>) -> String {
    let Some(pattern) = bundle.get_message(id).and_then(|message| message.value()) else {
        return id.to_owned();
    };
    // Formatting errors (e.g. a missing argument) are collected here and
    // dropped: Fluent still returns the best-effort text.
    let mut errors = Vec::new();
    bundle
        .format_pattern(pattern, args, &mut errors)
        .into_owned()
}

/// Looks up an argument-less message and returns it as a `&'static str`.
///
/// Some `midgard` widgets (`menu_row`, `section_label`, `empty_state`)
/// borrow their label as `&'a str` for as long as the returned `Element`
/// lives, so a freshly built `String` cannot be handed to them. Messages
/// without arguments never change, so each one is formatted once, kept for
/// the rest of the process, and handed out by reference.
///
/// Teaching note: `Box::leak` turns an owned `String` into a reference that
/// is never freed. That is normally a leak; here it is bounded, because the
/// cache holds at most one entry per catalogue id (there are a few hundred
/// of them, ever) and `id` must itself be `'static`, so it cannot be fed
/// user data. Use [`tr!`] when you need an owned `String`, or have arguments.
pub fn lookup_static(id: &'static str) -> &'static str {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    // A poisoned lock means another thread panicked mid-insert; the id
    // itself is the same fallback a missing message gets.
    let Ok(mut cache) = cache.lock() else {
        return id;
    };
    cache
        .entry(id)
        .or_insert_with(|| Box::leak(lookup(id, None).into_boxed_str()))
}

/// Whether the shipped catalogue defines `id`. Used by the tests.
#[cfg(test)]
fn has_message(id: &str) -> bool {
    bundle().has_message(id)
}

/// Looks up a message, optionally with named arguments.
///
/// `tr!("id")`, or `tr!("id", name = value, count = n)`. Values are anything
/// Fluent accepts: strings (`&str`, `String`, `Cow<str>`) and integers.
/// Integers are what plural selectors in the catalogue switch on.
#[macro_export]
macro_rules! tr {
    ($id:literal $(,)?) => {
        $crate::i18n::lookup($id, ::core::option::Option::None)
    };
    ($id:literal, $($name:ident = $value:expr),+ $(,)?) => {{
        // Teaching note: `$(...)+` repeats once per `name = value` pair.
        // `stringify!($name)` turns the identifier into the argument's name.
        let mut args = $crate::i18n::Args::new();
        $( args.set(::core::stringify!($name), $value); )+
        $crate::i18n::lookup($id, ::core::option::Option::Some(&args))
    }};
}

/// Like `tr!("id")` but returns a `&'static str`, for widgets that borrow
/// their label (see [`lookup_static`]). Takes no arguments.
#[macro_export]
macro_rules! tr_static {
    ($id:literal $(,)?) => {
        $crate::i18n::lookup_static($id)
    };
}

/// Marks a message id that is stored rather than looked up on the spot (a
/// `static` table row). Expands to the literal itself; resolve it later with
/// [`lookup`]. The id-coverage test treats it like [`tr!`].
#[macro_export]
macro_rules! msg {
    ($id:literal $(,)?) => {
        $id
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- catalogue ---

    #[test]
    fn catalogue_parses_without_errors() {
        // `try_new` hands back the partial resource *and* the errors;
        // here any error fails the test.
        let parsed = FluentResource::try_new(EN_US.to_owned());
        assert!(
            parsed.is_ok(),
            "files.ftl has syntax errors: {:?}",
            parsed.err().map(|(_, errors)| errors)
        );
    }

    #[test]
    fn broken_catalogue_still_serves_the_entries_that_parsed() {
        let bundle = build_bundle("good = Fine\n!!! not a message\n\nalso-good = Also fine\n");
        assert_eq!(format_with(&bundle, "good", None), "Fine");
        assert_eq!(format_with(&bundle, "also-good", None), "Also fine");
    }

    // --- missing ids ---

    #[test]
    fn missing_id_renders_the_id_itself() {
        assert_eq!(tr!("no-such-message-id"), "no-such-message-id");
        assert_eq!(tr!("no-such-message-id", name = "x"), "no-such-message-id");
    }

    #[test]
    fn static_lookup_is_cached_and_falls_back_to_the_id() {
        let first = tr_static!("no-such-static-id");
        assert_eq!(first, "no-such-static-id");
        // Same id twice hands out the same leaked allocation.
        assert!(std::ptr::eq(first, tr_static!("no-such-static-id")));
    }

    #[test]
    fn empty_id_does_not_panic() {
        assert_eq!(lookup("", None), "");
    }

    // --- the shipped catalogue keeps the wording the literals had ---

    #[test]
    fn plain_messages_keep_their_original_wording() {
        let expected = [
            ("window-title", "Files"),
            ("action-cancel", "Cancel"),
            ("action-close", "Close"),
            ("status-loading", "Loading\u{2026}"),
            ("header-hidden", "Hidden"),
            (
                "breadcrumb-path-placeholder",
                "scheme://host/path or /a/local/path",
            ),
            ("sidebar-removable", "REMOVABLE"),
            ("sidebar-connect", "Connect to Server\u{2026}"),
            ("dirview-empty", "This folder is empty"),
            ("dirview-column-name", "Name"),
            ("dirview-column-size", "Size"),
            ("dirview-column-modified", "Date modified"),
            ("dirview-rename-placeholder", "Name"),
            ("dirview-rename-invalid", "Enter a valid name"),
            ("dirview-new-folder-name", "New Folder"),
            ("dirview-new-file-name", "New File"),
            ("menu-open", "Open"),
            ("menu-open-with", "Open with\u{2026}"),
            ("menu-open-in-terminal", "Open in terminal"),
            ("menu-copy", "Copy"),
            ("menu-cut", "Cut"),
            ("menu-paste", "Paste"),
            ("menu-rename", "Rename\u{2026}"),
            ("menu-move-to-trash", "Move to Trash"),
            ("menu-delete", "Delete"),
            ("menu-new-folder", "New Folder"),
            ("menu-new-file", "New File"),
            ("menu-properties", "Properties"),
            ("menu-folder-properties", "Folder properties"),
            ("menu-nothing-selected", "Nothing selected"),
            ("menu-no-known-app", "No known app for this file type"),
            ("conflict-keep-both", "Keep both"),
            ("conflict-overwrite", "Overwrite"),
            ("conflict-skip", "Skip"),
            (
                "conflict-apply-to-all",
                "Apply to all conflicts in this operation",
            ),
            ("connect-title", "Connect to Server"),
            ("connect-connecting", "Connecting\u{2026}"),
            ("connect-uri-placeholder", "sftp://user@host/path"),
            (
                "connect-enter-uri",
                "Enter a server URI, e.g. sftp://user@host/path",
            ),
            (
                "connect-no-saved-servers",
                "No saved servers yet \u{2014} add a [[server]] entry to files.toml.",
            ),
            ("connect-saved-servers", "SAVED SERVERS"),
            ("connect-connect", "Connect"),
            ("connect-trust", "Trust & Connect"),
            ("connect-dont-trust", "Don't Trust"),
            ("connect-passphrase-placeholder", "Passphrase"),
            ("connect-password-placeholder", "Password"),
            ("connect-submit", "Submit"),
            ("connect-skip-key", "Skip This Key"),
            ("properties-calculating", "Calculating\u{2026}"),
            ("properties-location", "Location"),
            ("properties-kind", "Kind"),
            ("properties-size", "Size"),
            ("properties-modified", "Modified"),
            ("properties-permissions", "Permissions"),
            ("properties-kind-symlink", "Symlink"),
            ("properties-kind-folder", "Folder"),
            ("undo-button", "Undo"),
            ("trash-title", "Trash"),
            ("trash-empty-state", "Trash is empty"),
            ("trash-empty-button", "Empty Trash"),
            (
                "trash-confirm-empty",
                "Permanently delete everything in the trash?",
            ),
            ("trash-restore", "Restore"),
        ];
        for (id, text) in expected {
            assert_eq!(lookup(id, None), text, "{id}");
        }
    }

    #[test]
    fn messages_with_arguments_keep_their_original_wording() {
        assert_eq!(
            tr!("conflict-title", name = "a b.txt"),
            "“a b.txt” already exists"
        );
        assert_eq!(
            tr!("conflict-body", dest = "/d/x", source = "/s/x"),
            "/d/x is already there. What should happen to /s/x?"
        );
        assert_eq!(
            tr!("error-no-backend", scheme = "ftp"),
            "no backend for scheme \"ftp\""
        );
        assert_eq!(
            tr!("error-create-left", reason = "permission denied"),
            "permission denied, and a file may be left under that name"
        );
        assert_eq!(
            tr!("error-trash-internal", detail = "boom"),
            "internal error talking to the trash: boom"
        );
        assert_eq!(
            tr!("dirview-name-with-counter", base = "New Folder", n = 2u32),
            "New Folder (2)"
        );
        assert_eq!(
            tr!(
                "connect-host-key-detail",
                key_type = "ssh-ed25519",
                fingerprint = "SHA256:abc"
            ),
            "ssh-ed25519 SHA256:abc\nThis server has never been connected to before. \
             Only trust it if you recognize this fingerprint."
        );
        assert_eq!(
            tr!("connect-passphrase-for", path = "/k/id"),
            "Passphrase for /k/id"
        );
        assert_eq!(
            tr!("progress-copying", done = 1usize, total = 3usize),
            "Copying\u{2026} 1 of 3"
        );
        assert_eq!(
            tr!(
                "progress-moving-named",
                name = "a.txt",
                done = 2usize,
                total = 3usize
            ),
            "Moving a.txt\u{2026} 2 of 3"
        );
        assert_eq!(
            tr!("properties-items-selected", count = 5usize),
            "5 items selected"
        );
        assert_eq!(
            tr!("properties-mode", symbolic = "rwxr-xr-x", octal = "755"),
            "rwxr-xr-x (755)"
        );
    }

    /// The sentences of `core/` and `modules/`, as they read when they were
    /// literals there.
    #[test]
    fn lower_layer_messages_keep_their_original_wording() {
        let plain = [
            ("undo-label-nothing", "Nothing to undo"),
            ("vfs-operation-links", "creating links"),
            ("vfs-operation-permissions", "changing permissions"),
            ("vfs-operation-free-space", "reporting free space"),
            ("vfs-operation-other", "that operation"),
            ("remote-cancelled", "connection cancelled"),
            (
                "sftp-no-host-key-listener",
                "nobody was listening for the host-key prompt",
            ),
            ("sftp-host-key-rejected", "the host key was not trusted"),
            (
                "sftp-host-key-timed-out",
                "timed out waiting for host-key confirmation",
            ),
            (
                "sftp-no-password-listener",
                "nobody was listening for the password prompt",
            ),
            (
                "trash-no-home",
                "no $HOME to resolve a trash directory from",
            ),
            (
                "trash-no-user-id",
                "couldn't parse the current user id from /proc/self/status",
            ),
        ];
        for (id, text) in plain {
            assert_eq!(lookup(id, None), text, "{id}");
        }
        assert_eq!(
            tr!("undo-delete-internal", detail = "d"),
            "internal error undoing a delete: d"
        );
        assert_eq!(
            tr!("vfs-internal-working", location = "/l", detail = "d"),
            "internal error working on /l: d"
        );
        assert_eq!(
            tr!("vfs-internal-writing", location = "/l", detail = "d"),
            "internal error writing /l: d"
        );
        assert_eq!(
            tr!("vfs-write-failed", location = "/l"),
            "writing /l failed"
        );
        assert_eq!(
            tr!("remote-not-compiled", scheme = "sftp"),
            "no backend for scheme \"sftp\" (this build was compiled without it)"
        );
        assert_eq!(
            tr!("sftp-timed-out", host = "h", port = "2222"),
            "timed out connecting to h:2222"
        );
        assert_eq!(
            tr!("sftp-subsystem-failed", host = "h", detail = "d"),
            "sftp subsystem on h failed to start: d"
        );
        assert_eq!(
            tr!("sftp-known-hosts-failed", detail = "d"),
            "known_hosts check failed: d"
        );
        assert_eq!(
            tr!("sftp-known-hosts-internal", detail = "d"),
            "internal error checking known_hosts: d"
        );
        assert_eq!(
            tr!("trash-no-file-name", path = "/p"),
            "/p has no file name to trash"
        );
        assert_eq!(
            tr!("trash-no-directory", path = "/p", reason = "r"),
            "couldn't create a trash directory on /p (r) \u{2014} delete permanently instead"
        );
        assert_eq!(
            tr!("trash-not-a-directory", path = "/p"),
            "/p exists and isn't a directory"
        );
        assert_eq!(
            tr!("trash-no-free-slot", name = "n"),
            "couldn't find a free trash slot for n"
        );
        assert_eq!(
            tr!("trash-status-unreadable", detail = "d"),
            "couldn't read /proc/self/status: d"
        );
        assert_eq!(
            tr!("clipboard-internal", detail = "d"),
            "internal error talking to the Wayland clipboard: d"
        );
        assert_eq!(
            tr!("copy-name", stem = "a", extension = ".txt"),
            "a (copy).txt"
        );
        assert_eq!(tr!("copy-name", stem = "a", extension = ""), "a (copy)");
        assert_eq!(
            tr!(
                "copy-name-numbered",
                stem = "a",
                n = "1000",
                extension = ".txt"
            ),
            "a (copy 1000).txt"
        );
    }

    #[test]
    fn properties_size_pluralises_item_for_zero_one_and_many() {
        let size = |count: usize| tr!("properties-size-and-count", size = "12.3 MB", count = count);
        assert_eq!(size(0), "12.3 MB \u{2014} 0 items");
        assert_eq!(size(1), "12.3 MB \u{2014} 1 item");
        assert_eq!(size(4), "12.3 MB \u{2014} 4 items");
        assert_eq!(size(12_345), "12.3 MB \u{2014} 12345 items");
    }

    // --- arguments and plurals ---

    fn test_bundle() -> FluentBundle<FluentResource> {
        build_bundle(
            "greet = Hello, { $name }.\n\
             count =\n    { $n ->\n        [one] { $n } item\n       *[other] { $n } items\n    }\n",
        )
    }

    #[test]
    fn arguments_are_interpolated_without_bidi_marks() {
        let bundle = test_bundle();
        let mut args = Args::new();
        args.set("name", "report.txt");
        assert_eq!(
            format_with(&bundle, "greet", Some(&args)),
            "Hello, report.txt."
        );
    }

    #[test]
    fn plural_forms_for_zero_one_and_many() {
        let bundle = test_bundle();
        let count = |n: usize| {
            let mut args = Args::new();
            args.set("n", n);
            format_with(&bundle, "count", Some(&args))
        };
        assert_eq!(count(0), "0 items");
        assert_eq!(count(1), "1 item");
        assert_eq!(count(2), "2 items");
        assert_eq!(count(1234), "1234 items");
    }

    #[test]
    fn missing_argument_does_not_panic() {
        let bundle = test_bundle();
        let rendered = format_with(&bundle, "greet", None);
        assert!(rendered.starts_with("Hello, "), "got {rendered:?}");
    }

    #[test]
    fn filenames_pass_through_verbatim_including_fluent_syntax() {
        let bundle = test_bundle();
        let name = std::ffi::OsString::from("{ $n } -> [one] \u{fffd}.txt");
        let mut args = Args::new();
        args.set("name", name.to_string_lossy());
        assert_eq!(
            format_with(&bundle, "greet", Some(&args)),
            "Hello, { $n } -> [one] \u{fffd}.txt."
        );
    }

    // --- source scans: ids exist, no stray literals ---

    use std::collections::BTreeSet;
    use std::ops::Range;
    use std::path::{Component, Path, PathBuf};

    /// One string literal found in a source file.
    struct Literal {
        /// Contents between the quotes, escapes left as written.
        text: String,
        /// 1-based line the literal starts on.
        line: usize,
        /// The source text before the literal (for context checks).
        before: String,
    }

    /// Rust source taken apart only as far as the scans below need. Not a
    /// full lexer, but it knows where comments, strings and character literals
    /// are, so that nothing written inside one is taken for code.
    struct Lexed {
        /// The source with every comment, and the inside of every string and
        /// character literal, turned into spaces. It has as many characters
        /// and lines as the source, so a position means the same in both.
        code: Vec<char>,
        /// The string literals, in order: where each one starts (its `r` or
        /// its quote) and where its text is.
        strings: Vec<(usize, Range<usize>)>,
    }

    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// Turns a range into spaces and leaves its line breaks.
    fn blank(chars: &mut [char], range: Range<usize>) {
        for c in chars.get_mut(range).unwrap_or_default() {
            if *c != '\n' {
                *c = ' ';
            }
        }
    }

    fn lex(chars: &[char]) -> Lexed {
        let at = |i: usize| chars.get(i).copied();
        let mut code = chars.to_vec();
        let mut strings = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '/' if at(i + 1) == Some('/') => {
                    let start = i;
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                    blank(&mut code, start..i);
                }
                '/' if at(i + 1) == Some('*') => {
                    // Block comments nest.
                    let (start, mut depth) = (i, 0);
                    while i < chars.len() {
                        if chars[i] == '/' && at(i + 1) == Some('*') {
                            depth += 1;
                            i += 2;
                        } else if chars[i] == '*' && at(i + 1) == Some('/') {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    blank(&mut code, start..i);
                }
                '\'' => {
                    // A character literal ('x', '\n', '{') or a lifetime ('a).
                    let end = if at(i + 1) == Some('\\') {
                        // Past the quote, the backslash and what it escapes,
                        // which may be a quote itself.
                        (i + 3..chars.len()).find(|&j| chars[j] == '\'')
                    } else {
                        (at(i + 2) == Some('\'')).then_some(i + 2)
                    };
                    match end {
                        Some(end) => {
                            blank(&mut code, i + 1..end);
                            i = end + 1;
                        }
                        None => i += 1,
                    }
                }
                // r"..." and r#"..."#, also after the `b` of a byte string or
                // the `c` of a C string.
                'r' if matches!(at(i + 1), Some('"' | '#'))
                    && match chars[..i] {
                        [.., before, 'b' | 'c'] => !is_ident(before),
                        [.., before] => !is_ident(before) || matches!(chars[..i], ['b' | 'c']),
                        [] => true,
                    } =>
                {
                    let mut quote = i + 1;
                    while at(quote) == Some('#') {
                        quote += 1;
                    }
                    if at(quote) != Some('"') {
                        // A raw identifier, such as `r#type`.
                        i += 1;
                        continue;
                    }
                    let hashes = quote - i - 1;
                    let start = quote + 1;
                    let end = (start..chars.len())
                        .find(|&end| {
                            chars[end] == '"' && (1..=hashes).all(|k| at(end + k) == Some('#'))
                        })
                        .unwrap_or(chars.len());
                    blank(&mut code, start..end);
                    strings.push((i, start..end));
                    i = end + 1 + hashes;
                }
                '"' => {
                    let start = i + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end] != '"' {
                        end += if chars[end] == '\\' { 2 } else { 1 };
                    }
                    let end = end.min(chars.len());
                    blank(&mut code, start..end);
                    strings.push((i, start..end));
                    i = end + 1;
                }
                _ => i += 1,
            }
        }
        Lexed { code, strings }
    }

    /// Finds the string literals in Rust source.
    fn literals(source: &str) -> Vec<Literal> {
        let chars: Vec<char> = source.chars().collect();
        let (mut line, mut counted) = (1, 0);
        lex(&chars)
            .strings
            .into_iter()
            .map(|(start, text)| {
                line += chars[counted..start].iter().filter(|c| **c == '\n').count();
                counted = start;
                Literal {
                    text: chars[text].iter().collect(),
                    line,
                    before: chars[..start].iter().collect(),
                }
            })
            .collect()
    }

    /// One `#[...]` or `#![...]`.
    struct Attribute {
        /// From the `#` to after the `]`.
        span: Range<usize>,
        /// `#![...]`, which belongs to what it is written inside.
        inner: bool,
        /// What is between the brackets, without whitespace.
        body: String,
    }

    impl Attribute {
        fn name(&self) -> &str {
            self.body.split(|c| !is_ident(c)).next().unwrap_or_default()
        }
    }

    /// The position of the bracket that closes the one at `open`, or the end.
    fn closing(code: &[char], open: usize) -> usize {
        let mut depth = 0;
        for (i, c) in code.iter().enumerate().skip(open) {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        code.len()
    }

    /// The attributes of lexed code, in order.
    fn attributes(code: &[char]) -> Vec<Attribute> {
        let mut found = Vec::new();
        let mut i = 0;
        while i < code.len() {
            let inner = code.get(i + 1) == Some(&'!');
            let open = i + 1 + usize::from(inner);
            if code[i] != '#' || code.get(open) != Some(&'[') {
                i += 1;
                continue;
            }
            let close = closing(code, open);
            let end = code.len().min(close + 1);
            found.push(Attribute {
                span: i..end,
                inner,
                body: code[open + 1..close]
                    .iter()
                    .filter(|c| !c.is_whitespace())
                    .collect(),
            });
            i = end;
        }
        found
    }

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// The top folder of the repository, two above this crate's manifest.
    /// The catalogue holds the app's texts too, so its sources are read as
    /// well as the library's.
    fn repository() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the manifest is in explorer/crate")
    }

    /// The Rust files under a folder of the repository. A folder without any
    /// has moved, and would go unread without this check.
    fn files_under(relative: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        rust_files(&repository().join(relative), &mut out);
        assert!(!out.is_empty(), "no Rust files in {relative}");
        out.sort();
        out
    }

    /// Whether a `cfg` predicate holds in test builds only: `test`, or an
    /// `all(...)` with such a part. `any(test, ...)` and `not(test)` also
    /// hold in the program that ships.
    fn needs_test(predicate: &str) -> bool {
        if predicate == "test" {
            return true;
        }
        let Some(parts) = predicate
            .strip_prefix("all(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return false;
        };
        let (mut depth, mut start) = (0, 0);
        for (i, c) in parts.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    if needs_test(&parts[start..i]) {
                        return true;
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        needs_test(&parts[start..])
    }

    /// Where the item, field or statement that starts at `from` ends.
    fn item_end(code: &[char], from: usize) -> usize {
        // Its first two words say what kind it is. Attributes and the
        // `(crate)` of a visibility are not words of it.
        let mut head = code[from..].iter().collect::<String>();
        while let Some(rest) = head.trim_start().strip_prefix('#') {
            let chars: Vec<char> = rest.chars().collect();
            head = chars[chars.len().min(closing(&chars, 0) + 1)..]
                .iter()
                .collect();
        }
        let mut words = head.trim_start();
        if let Some(rest) = words.strip_prefix("pub") {
            words = rest.trim_start();
            if words.starts_with('(') {
                words = words.split_once(')').map_or("", |(_, rest)| rest);
            }
        }
        let mut words = words
            .split(|c| !is_ident(c))
            .filter(|word| !word.is_empty());
        let (first, second) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        // A `;` alone ends these, whatever braces their value has.
        let to_semicolon = matches!(first, "let" | "static" | "type" | "use")
            || (first == "const" && second != "fn");
        // What is not one of these, such as a field, also ends at a comma.
        let item = to_semicolon
            || matches!(
                first,
                "async"
                    | "const"
                    | "enum"
                    | "extern"
                    | "fn"
                    | "impl"
                    | "macro_rules"
                    | "mod"
                    | "struct"
                    | "trait"
                    | "unsafe"
            );
        let mut depth = 0;
        for (i, c) in code.iter().enumerate().skip(from) {
            match c {
                '(' | '[' | '{' => depth += 1,
                // The block around the item closes.
                ')' | ']' | '}' if depth == 0 => return i,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 && *c == '}' && !to_semicolon {
                        return i + 1;
                    }
                }
                ';' if depth == 0 => return i + 1,
                ',' if depth == 0 && !item => return i + 1,
                _ => {}
            }
        }
        code.len()
    }

    /// The production part of a file, with every `#[cfg(test)]` item blanked
    /// out. Line breaks stay, so line numbers stay true.
    fn production_part(source: &str) -> String {
        let mut chars: Vec<char> = source.chars().collect();
        let code = lex(&chars).code;
        let mut dropped = 0;
        for attribute in attributes(&code) {
            let test = !attribute.inner
                && attribute
                    .body
                    .strip_prefix("cfg(")
                    .and_then(|rest| rest.strip_suffix(')'))
                    .is_some_and(|predicate| needs_test(predicate.trim_end_matches(',')));
            if test && attribute.span.start >= dropped {
                dropped = item_end(&code, attribute.span.end);
                blank(&mut chars, attribute.span.start..dropped);
            }
        }
        chars.into_iter().collect()
    }

    /// Whether the text before a literal ends with one of `openers`
    /// (`tr!(`, `eprintln!(`, ...), ignoring whitespace. The opener must
    /// start a token: `str!(` does not count as `tr!(`.
    fn follows(literal: &Literal, openers: &[&str]) -> bool {
        let before = literal.before.trim_end();
        openers.iter().any(|opener| {
            before.strip_suffix(opener).is_some_and(|rest| {
                !rest
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
    }

    #[test]
    fn production_part_drops_only_test_code() {
        let source = "\
fn before() { let a = \"kept before\"; }
#[cfg(test)]
mod test_support;
fn after_mod() { let b = \"Totally visible text\"; }
struct S;
impl S {
    #[cfg(test)]
    fn only_in_tests(&self) {
        let c = \"test only {\";
        if true {
            let _ = 1;
        }
    }
    fn production(&self) { let d = \"kept after fn\"; }
}
#[cfg(test)]
mod tests {
    fn t() { let e = \"dropped\"; }
}
";
        let kept = production_part(source);
        let texts: Vec<String> = literals(&kept).into_iter().map(|l| l.text).collect();
        assert_eq!(
            texts,
            ["kept before", "Totally visible text", "kept after fn"]
        );
        // Line numbers survive, so reports point at the right line.
        let visible = literals(&kept)
            .into_iter()
            .find(|l| l.text == "Totally visible text");
        assert_eq!(visible.map(|l| l.line), Some(4));
    }

    #[test]
    fn follows_matches_whole_macro_names_only() {
        let lit = |before: &str| Literal {
            text: String::new(),
            line: 1,
            before: before.to_owned(),
        };
        assert!(follows(&lit("x = tr!("), &["tr!("]));
        assert!(follows(&lit("(\n  tr!(\n"), &["tr!("]));
        assert!(follows(&lit("tr!("), &["tr!("]));
        assert!(!follows(&lit("let s = str!("), &["tr!("]));
        assert!(!follows(&lit("my_tr!("), &["tr!("]));
    }

    #[test]
    fn every_message_id_used_in_code_exists_in_the_catalogue() {
        let mut checked = 0;
        let mut missing = Vec::new();
        for file in ["src", "explorer/src"].into_iter().flat_map(files_under) {
            if file.ends_with("i18n.rs") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            for literal in literals(&source) {
                if follows(&literal, &["tr!(", "tr_static!(", "msg!("]) {
                    checked += 1;
                    if !has_message(&literal.text) {
                        missing.push(format!(
                            "{}:{}: {}",
                            file.display(),
                            literal.line,
                            literal.text
                        ));
                    }
                }
            }
        }
        assert!(
            checked > 0,
            "found no tr!/msg! uses; is the scanner broken?"
        );
        assert!(
            missing.is_empty(),
            "ids missing from files.ftl:\n{}",
            missing.join("\n")
        );
    }

    /// Literals that are deliberately not catalogue messages: protocol
    /// names, environment variables and filename templates. Each entry is
    /// (file suffix, literal, reason). Adding to this list needs a reason a
    /// translator would agree with.
    const ALLOWED_LITERALS: &[(&str, &str, &str)] = &[(
        "src/app/folders.rs",
        "HOME",
        "environment variable name, not text shown to a user",
    )];

    /// The rest of the allowlist: text in `core/` and `modules/` that is never
    /// translated, as (file suffix, reason, literals).
    const UNTRANSLATED: &[(&str, &str, &[&str])] = &[
        (
            "src/core/apps.rs",
            "desktop-entry and mimeapps.list syntax",
            &[
                "[Desktop Entry]",
                "Name",
                "Exec",
                "Terminal",
                "NoDisplay",
                "Hidden",
                "MimeType",
                "[Default Applications]",
                "[Added Associations]",
                "[Removed Associations]",
                "%F",
                "%U",
                "%D",
                "%N",
            ],
        ),
        (
            "src/core/apps.rs",
            "environment variable names",
            &[
                "XDG_CONFIG_HOME",
                "XDG_CONFIG_DIRS",
                "XDG_DATA_HOME",
                "XDG_DATA_DIRS",
                "HOME",
                "TERMINAL",
            ],
        ),
        (
            "src/core/failure.rs",
            "the OS error suffix that is searched for",
            &["(os error {errno})", "(os error "],
        ),
        (
            "src/core/fs/ops/modes.rs",
            "a /proc field name",
            &["Umask:"],
        ),
        (
            "src/core/fs/trash.rs",
            "the .trashinfo format, /proc and trash directory names",
            &[
                "[Trash Info]\\nPath={encoded_path}\\nDeletionDate={deletion_date}\\n",
                ".Trash",
                ".Trash-{uid}",
                "Uid:",
                "Trash",
                "Path=",
                "DeletionDate=",
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            ],
        ),
        (
            "src/core/fs/trash.rs",
            "environment variable names",
            &["XDG_DATA_HOME", "HOME"],
        ),
        (
            "src/core/open_copy.rs",
            "environment variable names",
            &["XDG_CACHE_HOME", "HOME"],
        ),
        (
            "src/core/places.rs",
            "user-dirs.dirs keys and environment variable names",
            &[
                "XDG_DESKTOP_DIR",
                "XDG_DOWNLOAD_DIR",
                "XDG_TEMPLATES_DIR",
                "XDG_PUBLICSHARE_DIR",
                "XDG_DOCUMENTS_DIR",
                "XDG_MUSIC_DIR",
                "XDG_PICTURES_DIR",
                "XDG_VIDEOS_DIR",
                "$HOME",
                "XDG_CONFIG_HOME",
            ],
        ),
        (
            "src/core/state.rs",
            "log only: warnings about the state file",
            &[
                "last-location is not a string \u{2014} ignored",
                "window size is missing or out of range \u{2014} using the default",
                "folder is not an array of tables \u{2014} ignored",
                "a folder entry is malformed \u{2014} skipped",
                "state could not be serialised",
            ],
        ),
        (
            "src/core/state.rs",
            "environment variable names",
            &["XDG_STATE_HOME", "HOME"],
        ),
        (
            "src/core/thumbs.rs",
            "environment variable names and PNG chunk keys",
            &[
                "XDG_CACHE_HOME",
                "HOME",
                "Thumb::URI",
                "Thumb::MTime",
                "Thumb::Size",
                "X-Skidbladnir::MTimeNanos",
            ],
        ),
        (
            "src/core/thumbs.rs",
            "log only, and a Debug rendering",
            &["cache path has no parent", "ThumbHandle(..)"],
        ),
        (
            "src/core/udisks.rs",
            "D-Bus signal and property names",
            &[
                "CryptoBackingDevice",
                "GetManagedObjects",
                "HintIgnore",
                "IdLabel",
                "Drive",
                "Removable",
                "MountPoints",
                "NameOwnerChanged",
            ],
        ),
        (
            "src/core/vfs.rs",
            "FakeBackend, the test double",
            &[
                "FakeBackend can't read {location}",
                "FakeBackend can't write {location}",
                "FakeBackend can't mkdir {location}",
                "FakeBackend can't rename {from}",
                "FakeBackend can't remove {location}",
                "FakeBackend can't set times on {location}",
                "FakeBackend has no space numbers for {location}",
            ],
        ),
        (
            "src/modules/sftp.rs",
            "environment variable names",
            &["USER", "HOME"],
        ),
    ];

    /// `text` without its `{...}` format placeholders, so that a variable name
    /// is not read as a word: `"{location}: {err}"` has nothing to translate.
    /// `{{` and `}}` are braces that are shown, not placeholders: what they
    /// enclose is read like any other text.
    fn without_placeholders(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find(['{', '}']) {
            let (before, found) = rest.split_at(at);
            out.push_str(before);
            if found.starts_with("{{") || found.starts_with("}}") {
                out.push_str(&found[..1]);
                rest = &found[2..];
                continue;
            }
            // `\u{..}` is a character, not a placeholder.
            let placeholder = found.starts_with('{') && !before.ends_with("\\u");
            match found.find('}') {
                Some(end) if placeholder => rest = &found[end + 1..],
                _ => {
                    out.push_str(&found[..1]);
                    rest = &found[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// Heuristic for "a human reads this": it has a letter, and either a
    /// space, a leading capital, or a typographic character. Identifiers
    /// ("inode/directory", "skidbladnir-rename-input") pass; "Name", "Open
    /// with…" and "No known app" do not.
    fn looks_user_visible(text: &str) -> bool {
        let text = &without_placeholders(text);
        let has_letter = text.chars().any(|c| c.is_alphabetic());
        let first_letter_upper = text
            .chars()
            .find(|c| c.is_alphabetic())
            .is_some_and(|c| c.is_uppercase());
        has_letter
            && (text.contains(' ')
                || first_letter_upper
                || text.contains('\u{2026}')
                || text.contains("\\u{"))
    }

    /// Attributes whose texts are for the compiler or for developers. A text
    /// in any other attribute, such as `#[error("...")]`, may reach a person.
    const SILENT_ATTRIBUTES: &[&str] = &[
        "allow",
        "cfg",
        "deny",
        "deprecated",
        "doc",
        "expect",
        "forbid",
        "ignore",
        "must_use",
        "path",
        "should_panic",
        "warn",
    ];

    /// The literals of one source file that read like text for a person,
    /// with their line numbers, before the allowlist is applied.
    fn visible_literals(source: &str) -> Vec<(usize, String)> {
        let production = production_part(source);
        let chars: Vec<char> = production.chars().collect();
        let silent: Vec<Range<usize>> = attributes(&lex(&chars).code)
            .into_iter()
            .filter(|attribute| SILENT_ATTRIBUTES.contains(&attribute.name()))
            .map(|attribute| attribute.span)
            .collect();
        let mut found = Vec::new();
        for literal in literals(&production) {
            // Log text, id markers and embedded assets are not
            // user-visible.
            if follows(
                &literal,
                &[
                    "tr!(",
                    "tr_static!(",
                    "msg!(",
                    "eprintln!(",
                    "println!(",
                    "include_bytes!(",
                    "include_str!(",
                ],
            ) || !looks_user_visible(&literal.text)
            {
                continue;
            }
            let start = literal.before.chars().count();
            if silent.iter().any(|span| span.contains(&start)) {
                continue;
            }
            found.push((literal.line, literal.text));
        }
        found
    }

    /// One `mod name;` of a file.
    struct Declaration {
        name: String,
        /// What `#[path = "..."]` says, when the line has one.
        path: Option<String>,
        /// The folders of the `mod x {}` blocks the line is written inside.
        inline: PathBuf,
        under_test: bool,
    }

    /// The `mod name;` lines of a file.
    fn declarations(source: &str) -> Vec<Declaration> {
        let chars: Vec<char> = source.chars().collect();
        let Lexed { code, strings } = lex(&chars);
        let production: Vec<char> = production_part(source).chars().collect();
        let attributes = attributes(&code);
        let skip_space = |mut i: usize| {
            while code.get(i).is_some_and(|c| c.is_whitespace()) {
                i += 1;
            }
            i
        };
        let word = |mut i: usize| {
            let mut word = String::new();
            while let Some(c) = code.get(i).filter(|c| is_ident(**c) || **c == '#') {
                word.push(*c);
                i += 1;
            }
            (word, i)
        };

        let mut found = Vec::new();
        // The `mod x {}` blocks around `i`: where each ends, and its folder.
        let mut blocks: Vec<(usize, String)> = Vec::new();
        let mut path = None;
        let mut i = 0;
        while i < code.len() {
            blocks.retain(|(end, _)| *end > i);
            if let Some(attribute) = attributes.iter().find(|a| a.span.start == i) {
                if attribute.name() == "path" {
                    path = strings
                        .iter()
                        .find(|(start, _)| attribute.span.contains(start))
                        .map(|(_, text)| chars[text.clone()].iter().collect::<String>());
                }
                i = attribute.span.end;
                continue;
            }
            let (first, end) = word(i);
            if first.is_empty() {
                if matches!(code[i], ';' | '{' | '}') {
                    path = None;
                }
                i += 1;
                continue;
            }
            if first == "mod" {
                let (name, end) = word(skip_space(end));
                let name = name.trim_start_matches("r#").to_owned();
                let next = skip_space(end);
                match code.get(next) {
                    Some(';') => found.push(Declaration {
                        name,
                        path: path.take(),
                        inline: blocks.iter().map(|(_, folder)| folder).collect(),
                        under_test: production.get(i) != Some(&'m'),
                    }),
                    Some('{') => blocks.push((closing(&code, next), path.take().unwrap_or(name))),
                    _ => {}
                }
            }
            i = end;
        }
        found
    }

    /// `path` with its `.` and `..` parts worked out.
    fn normalized(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        out
    }

    /// The files (paths from the top of the repository) that are compiled for
    /// tests only. The `mod` lines are followed from the crate roots, as the
    /// compiler follows them: a file is test-only when a line under
    /// `#[cfg(test)]` leads to it and no other line does. A file or folder
    /// name alone proves nothing, and a file no line leads to is scanned.
    fn test_only_files(read: &dyn Fn(&Path) -> Option<String>) -> BTreeSet<PathBuf> {
        // Each entry: a file, the folder its modules are in, and whether it
        // was reached through test code.
        let mut queue: Vec<(PathBuf, PathBuf, bool)> =
            ["src/lib.rs", "src/main.rs", "explorer/src/lib.rs"]
                .into_iter()
                .map(Path::new)
                .map(|root| {
                    let folder = root.parent().unwrap_or(root);
                    (root.to_path_buf(), folder.to_path_buf(), false)
                })
                .collect();
        let mut seen = BTreeSet::new();
        let (mut shipped, mut tested) = (BTreeSet::new(), BTreeSet::new());
        while let Some(entry) = queue.pop() {
            if !seen.insert(entry.clone()) {
                continue;
            }
            let (file, folder, under_test) = entry;
            if under_test {
                tested.insert(file.clone());
            } else {
                shipped.insert(file.clone());
            }
            // One of `name.rs` and `name/mod.rs` is not there.
            let Some(source) = read(&file) else {
                continue;
            };
            for module in declarations(&source) {
                let under_test = under_test || module.under_test;
                let mut base = folder.join(&module.inline);
                if let Some(path) = module.path {
                    // Outside any block, a path starts where the file is.
                    if module.inline.as_os_str().is_empty() {
                        base = file.parent().map(Path::to_path_buf).unwrap_or_default();
                    }
                    let target = normalized(&base.join(path));
                    let folder = target.parent().map(Path::to_path_buf).unwrap_or_default();
                    queue.push((target, folder, under_test));
                } else {
                    let folder = base.join(&module.name);
                    let beside = base.join(format!("{}.rs", module.name));
                    queue.push((beside, folder.clone(), under_test));
                    queue.push((folder.join("mod.rs"), folder, under_test));
                }
            }
        }
        tested.difference(&shipped).cloned().collect()
    }

    /// Whether a file is compiled for tests only, see [`test_only_files`].
    fn test_only(file: &Path, read: &dyn Fn(&Path) -> Option<String>) -> bool {
        test_only_files(read).contains(file)
    }

    /// Both allowlists as one list of (file suffix, literal).
    fn allowlist() -> Vec<(&'static str, &'static str)> {
        let single = ALLOWED_LITERALS
            .iter()
            .map(|(suffix, text, _)| (*suffix, *text));
        let grouped = UNTRANSLATED
            .iter()
            .flat_map(|(suffix, _, texts)| texts.iter().map(move |text| (*suffix, *text)));
        single.chain(grouped).collect()
    }

    /// What a scan of some files found wrong.
    struct Audit {
        /// Text for a person that is not in the catalogue.
        stray: Vec<String>,
        /// Allowlist entries that excused nothing.
        unused: Vec<String>,
    }

    /// Scans (path, source) pairs against an allowlist.
    fn audit(files: &[(&str, &str)], allowed: &[(&str, &str)]) -> Audit {
        let mut used = vec![false; allowed.len()];
        let mut stray = Vec::new();
        for (path, source) in files {
            for (line, text) in visible_literals(source) {
                let mut excused = false;
                for (index, (suffix, entry)) in allowed.iter().enumerate() {
                    if path.ends_with(suffix) && *entry == text {
                        used[index] = true;
                        excused = true;
                    }
                }
                if !excused {
                    stray.push(format!("{path}:{line}: {text:?}"));
                }
            }
        }
        let unused = allowed
            .iter()
            .zip(used)
            .filter(|(_, used)| !used)
            .map(|((suffix, entry), _)| format!("{suffix}: {entry:?}"))
            .collect();
        Audit { stray, unused }
    }

    #[test]
    fn no_user_visible_literals() {
        let read = |path: &Path| std::fs::read_to_string(repository().join(path)).ok();
        let skipped = test_only_files(&read);
        let mut sources = Vec::new();
        for file in [
            "src/ui",
            "src/app",
            "src/core",
            "explorer/src/ui",
            "explorer/src/core",
            "explorer/src/modules",
        ]
        .into_iter()
        .flat_map(files_under)
        {
            let relative = file.strip_prefix(repository()).unwrap_or(&file);
            if skipped.contains(relative) {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            sources.push((file.to_string_lossy().into_owned(), source));
        }
        let files: Vec<(&str, &str)> = sources
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect();
        let found = audit(&files, &allowlist());
        assert!(
            found.stray.is_empty(),
            "user-visible literals must go through tr!/msg! and i18n/en-US/files.ftl:\n{}",
            found.stray.join("\n")
        );
        assert!(
            found.unused.is_empty(),
            "allowlist entries that match nothing; remove them:\n{}",
            found.unused.join("\n")
        );
    }

    #[test]
    fn scanner_skips_comments_chars_and_finds_strings() {
        let source = "// \"commented\"\nlet c = '\"'; let s = \"real one\"; /* \"block\" */\nlet r = r#\"raw \"q\"\"#;\n";
        let texts: Vec<String> = literals(source).into_iter().map(|l| l.text).collect();
        assert_eq!(texts, ["real one", "raw \"q\""]);
    }

    #[test]
    fn user_visible_heuristic_separates_prose_from_identifiers() {
        for prose in [
            "Name",
            "Open with\u{2026}",
            "no backend here",
            "Rename\\u{2026}",
            "{bytes} B",
            "{stem} (copy){extension}",
        ] {
            assert!(looks_user_visible(prose), "{prose}");
        }
        for ident in [
            "inode/directory",
            "skidbladnir-rename-input",
            "{}:{}",
            "{location}: {err}",
            "{size:.1} {label}",
            "/",
            "sftp",
        ] {
            assert!(!looks_user_visible(ident), "{ident}");
        }
    }

    #[test]
    fn refusal_literals_in_a_trait_default_are_reported() {
        let source = "\
async fn symlink(&self) -> Result<(), VfsError> {
    Err(VfsError::Unsupported { operation: \"creating links\".to_owned() })
}
async fn set_permissions(&self) -> Result<(), VfsError> {
    Err(VfsError::Unsupported { operation: \"changing permissions\".to_owned() })
}
async fn statfs(&self) -> Result<FsStats, VfsError> {
    Err(VfsError::Unsupported { operation: \"reporting free space\".into() })
}
";
        let found = audit(&[("src/core/vfs.rs", source)], &allowlist());
        assert_eq!(
            found.stray,
            [
                "src/core/vfs.rs:2: \"creating links\"",
                "src/core/vfs.rs:5: \"changing permissions\"",
                "src/core/vfs.rs:8: \"reporting free space\"",
            ]
        );
    }

    #[test]
    fn escaped_braces_do_not_hide_text() {
        for prose in ["{{no home}}", "{{{name}}} is gone", "{{Trash}}"] {
            assert!(looks_user_visible(prose), "{prose}");
        }
        for ident in ["{{}}", "{{{name}}}", "{{{}:{}}}"] {
            assert!(!looks_user_visible(ident), "{ident}");
        }
    }

    #[test]
    fn an_allowlist_entry_that_matches_nothing_is_reported() {
        let found = audit(
            &[("src/core/a.rs", "let a = \"Used here\";")],
            &[
                ("src/core/a.rs", "Used here"),
                ("src/core/a.rs", "Gone now"),
                ("src/core/b.rs", "Used here"),
            ],
        );
        assert!(found.stray.is_empty(), "{:?}", found.stray);
        assert_eq!(
            found.unused,
            [
                "src/core/a.rs: \"Gone now\"",
                "src/core/b.rs: \"Used here\"",
            ]
        );
    }

    #[test]
    fn only_files_declared_for_tests_are_skipped() {
        let sources = [
            ("src/lib.rs", "pub mod a;\npub mod b;\n"),
            (
                "src/a.rs",
                "\
#[cfg(test)]
pub(in crate::a) mod test_support;
mod depth_tests;
#[cfg(test)]
mod tests {
    mod renames;
}
",
            ),
            ("src/a/test_support.rs", "mod fake;\n"),
            ("src/b.rs", "mod tests;\n"),
            ("src/b/tests/mod.rs", "mod real;\n"),
        ];
        let read = |path: &Path| {
            sources
                .iter()
                .find(|(name, _)| path == Path::new(name))
                .map(|(_, source)| (*source).to_owned())
        };
        for skipped in [
            "src/a/test_support.rs",
            "src/a/test_support/fake.rs",
            "src/a/tests/renames.rs",
        ] {
            assert!(test_only(Path::new(skipped), &read), "{skipped}");
        }
        for scanned in [
            "src/a.rs",
            "src/a/depth_tests.rs",
            "src/b/tests/mod.rs",
            "src/b/tests/real.rs",
            "src/c/test_support.rs",
        ] {
            assert!(!test_only(Path::new(scanned), &read), "{scanned}");
        }
    }

    #[test]
    fn a_test_module_in_its_own_file_hides_nothing_after_it() {
        let source = "\
#[cfg(test)]
mod tests;
fn after() { let a = \"Still seen\"; }
";
        let texts: Vec<String> = literals(&production_part(source))
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(texts, ["Still seen"]);
    }

    /// The texts left in `source` once its test-only code is taken out.
    fn production_texts(source: &str) -> Vec<String> {
        literals(&production_part(source))
            .into_iter()
            .map(|l| l.text)
            .collect()
    }

    #[test]
    fn a_brace_in_a_character_literal_does_not_end_or_extend_a_test_item() {
        for c in ["'{'", "'}'", "b'{'", "b'}'"] {
            let source = format!(
                "#[cfg(test)]\nfn t<'a>(x: &'a str) {{\n    let c = {c};\n    let d = \"Test only\";\n}}\nfn after() {{ \"Seen after\"; }}\n"
            );
            assert_eq!(production_texts(&source), ["Seen after"], "{c}");
        }
    }

    #[test]
    fn a_brace_in_a_string_or_comment_does_not_end_or_extend_a_test_item() {
        for inside in [
            "let a = \"first\n}\nlast\";",
            "let a = \"first\n{\nlast\";",
            "let a = r#\"one \" }\n\" {{ two\"#;",
            "let a = br\"\\\"; let b = \"}\";",
            "let a = b\"}\";",
            "let a = \"// }\";",
            "/* { /* nested } */\n } */",
            "let a = '\\''; let b = '\\\\'; let c = '{';",
        ] {
            let source = format!(
                "#[cfg(test)]\nmod support {{\n    fn t() {{\n        {inside}\n        let d = \"Test only\";\n    }}\n}}\nfn after() {{ \"Seen after\"; }}\n"
            );
            assert_eq!(production_texts(&source), ["Seen after"], "{inside}");
        }
    }

    #[test]
    fn a_comment_after_a_test_module_line_hides_nothing_after_it() {
        for item in [
            "mod tests; // in tests.rs",
            "mod tests; /* in tests.rs */",
            "mod tests /* { */;",
        ] {
            let source = format!("#[cfg(test)]\n{item}\nfn after() {{ \"Still seen\"; }}\n");
            assert_eq!(production_texts(&source), ["Still seen"], "{item}");
        }
    }

    #[test]
    fn code_after_a_test_module_with_a_body_is_read() {
        let source = "\
#[cfg(test)]
mod tests {
    fn t() { \"Test only\"; }
}
fn after() { \"Still seen\"; }
";
        assert_eq!(production_texts(source), ["Still seen"]);
    }

    #[test]
    fn every_form_of_a_test_only_item_is_left_out() {
        for item in [
            "#[cfg(test)] fn t() { \"Test only\"; }",
            "#[cfg(test)]\nuse crate::{a, b};",
            "#[cfg(all(test, feature = \"sftp\"))]\nfn t() { \"Test only\"; }",
            "#[cfg(\n    all(\n        unix,\n        test,\n    )\n)]\nfn t() { \"Test only\"; }",
            "#[cfg(test)]\n#[expect(\n    dead_code,\n    reason = \"not } shown\"\n)]\nfn t() -> [u8; 2] {\n    \"Test only\";\n}",
            "#[cfg(test)]\nstatic NAMES: &[&str] = &[\n    \"Test only\",\n];",
        ] {
            let source = format!("{item}\nfn after() {{ \"Seen after\"; }}\n");
            assert_eq!(production_texts(&source), ["Seen after"], "{item}");
        }
        // A field ends at its comma, inside the braces of its struct.
        let source = "\
struct S {
    #[cfg(test)]
    probe: Probe,
    name: &'static str,
}
const C: S = S {
    #[cfg(test)]
    probe: probe(\"Test only\"),
    name: \"Seen field\",
};
";
        assert_eq!(production_texts(source), ["Seen field"]);
    }

    #[test]
    fn items_that_ship_are_not_taken_for_test_code() {
        for attribute in [
            "#[cfg(not(test))]",
            "#[cfg(any(test, unix))]",
            "#[cfg(all(unix, not(test)))]",
            "#[cfg(feature = \"test\")]",
            "// #[cfg(test)]",
        ] {
            let source = format!("{attribute}\nfn f() {{ \"Seen text\"; }}\n");
            assert!(
                production_texts(&source).contains(&"Seen text".to_owned()),
                "{attribute}"
            );
        }
    }

    #[test]
    fn a_literal_after_an_attribute_on_its_line_is_reported() {
        let source = "\
#[inline] fn a() -> &str { \"Shown first\" }
#[cfg(unix)] const B: &str = \"Shown second\";
#![allow(unused)] const C: &str = \"Shown third\";
#[error(\"Shown by an error\")]
#[doc = \"Not shown\"]
#[expect(dead_code, reason = \"Not shown\")]
#[must_use = \"Not shown\"]
#[expect(
    dead_code,
    reason = \"Not shown [either]\"
)]
fn d() {}
";
        let texts: Vec<String> = visible_literals(source)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            texts,
            [
                "Shown first",
                "Shown second",
                "Shown third",
                "Shown by an error"
            ]
        );
    }

    #[test]
    fn a_test_module_with_a_path_skips_the_file_it_names_and_no_other() {
        let sources = [
            ("src/lib.rs", "mod a;\nmod shared;\n"),
            (
                "src/a.rs",
                "\
#[cfg(test)]
#[path = \"support/double.rs\"] // shared with others
mod fake;
#[cfg(test)]
#[path = \"shared.rs\"]
mod again;
mod inline {
    #[cfg(test)]
    #[path = \"other.rs\"]
    mod probe;
}
",
            ),
            ("src/support/double.rs", "mod inner;\n"),
            ("src/support/inner.rs", ""),
            ("src/shared.rs", ""),
            ("src/a/fake.rs", ""),
            ("src/a/again.rs", ""),
            ("src/a/inline/other.rs", ""),
            ("src/a/inline/probe.rs", ""),
        ];
        let read = |path: &Path| {
            sources
                .iter()
                .find(|(name, _)| path == Path::new(name))
                .map(|(_, source)| (*source).to_owned())
        };
        for skipped in [
            "src/support/double.rs",
            "src/support/inner.rs",
            "src/a/inline/other.rs",
        ] {
            assert!(test_only(Path::new(skipped), &read), "{skipped}");
        }
        for scanned in [
            "src/shared.rs",
            "src/a/fake.rs",
            "src/a/again.rs",
            "src/a/inline/probe.rs",
        ] {
            assert!(!test_only(Path::new(scanned), &read), "{scanned}");
        }
    }
}
