//! The application core: the VFS trait and the pure data/comparators that
//! travel through it. iced-free (see CLAUDE.md's layering rule) — `ui/`
//! may depend on `core/`, never the other way around.

pub mod apps;
pub mod failure;
pub mod fs;
pub mod mime;
pub mod mounts;
pub mod places;
pub mod remote;
pub mod thumbs;
pub mod udisks;
pub mod vfs;
