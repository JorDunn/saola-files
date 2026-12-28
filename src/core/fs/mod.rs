//! Pure, iced-free directory-listing data and ordering: the model
//! ([`entry`]) and the comparators that sort it ([`sort`]), size/date text
//! formatting ([`format`]), the async copy/move op engine and in-app
//! clipboard ([`ops`], Stage 8), New File/New Folder ([`create`]), the hand-rolled freedesktop Trash
//! implementation ([`trash`], Stage 9), the session undo stack ([`undo`],
//! Stage 10), and the streaming directory-size counter behind the
//! properties dialog ([`size`], Stage 13). No blocking disk I/O here
//! directly, with one documented exception — `src/modules/` is where a
//! `FileEntry` gets built from a real backend, and `ops`/`undo`/`size` only
//! ever reach disk through the `Backend` trait, same as everything else in
//! this crate; `trash` is the second, deliberate exception to that rule
//! (see its own module doc comment for the full reasoning — the short
//! version: freedesktop Trash is inherently a local-filesystem concept with
//! no sane multi-backend abstraction, the `std::fs` counterpart to
//! `core/thumbs.rs`'s documented `iced` exception). `undo` reaches into
//! `trash` for one call (`trash::restore`), never `std::fs` directly.

pub mod bulk_rename;
pub mod create;
pub mod entry;
pub mod format;
pub mod move_record;
pub mod ops;
pub mod size;
pub mod sort;
pub mod trash;
pub mod undo;
pub mod undo_told;

/// How many folders inside one another any walk here goes into: the scan
/// before a copy, move or delete, those three themselves, Empty Trash and the
/// size counter. The one it starts from is the first.
///
/// No walk uses the stack for its depth, so this is not about crashing. It
/// ends a tree that has no end: a hostile server's, or a folder mounted
/// inside itself. Real trees stay far below (`node_modules` rarely passes
/// 50 levels).
pub(crate) const MAX_WALK_DEPTH: usize = 512;

/// The longest path Linux takes, with the zero byte that ends it.
pub(crate) const PATH_MAX: usize = 4096;
