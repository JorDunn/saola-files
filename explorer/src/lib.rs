//! Skidbladnir's directory view, places sidebar and file access, for a
//! program that wants to show and pick files: the file manager itself, and
//! others. It knows nothing of the file manager.
//!
//! # Using it
//!
//! A host owns the state and the window; `examples/pick.rs` is a whole one.
//!
//! - It keeps a [`ui::dirview::DirectoryView`] and a [`ui::sidebar::Sidebar`],
//!   draws them with [`ui::explorer::view`], and runs the view's
//!   `subscription`.
//! - It says how a view starts, which rows of its own the context menu has
//!   and what each key does with [`options::ViewOptions`].
//! - It passes the shared caches in when drawing: [`core::mime::MimeDb`],
//!   [`core::thumbs::ThumbCache`] and [`core::apps::AppsDb`].
//! - It carries out what the view asks for: `DirectoryView::update` returns a
//!   [`ui::dirview::Event`] for all that is not the view's own business, such
//!   as going to another folder, opening files or deleting them. An event the
//!   host ignores does nothing.
//!
//! # Layers
//!
//! `core/` never imports `ui/`, and has no iced except in `core/thumbs.rs`.
//! All file access goes through a [`core::vfs::Backend`] from [`modules`].
//! Texts come from the message catalogue ([`i18n`]), which the host's own
//! texts share.

pub mod action;
pub mod core;
pub mod i18n;
pub mod icons;
pub mod modules;
pub mod options;
#[cfg(test)]
mod test_dir;
pub mod ui;
#[cfg(test)]
mod wording_tests;
