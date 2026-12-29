//! The app's part of the UI: the window's chrome, the dialogs and notices, the
//! Trash view and the status bar. The directory view, the sidebar and the
//! toolbar are the library's, re-exported here so that all of it is `ui::`.
//!
//! Layering rule (see AGENTS.md): `ui/` may import `core/`, never
//! `integration/`.

pub use skidbladnir_explorer::ui::*;

pub mod card_input;
pub mod dialogs;
pub mod fitted_sentence;
pub mod focus_cycle;
pub mod fresh_pointer;
pub mod pinned_footer;
pub mod question_strip;
pub mod shield;
pub mod short_window;
pub mod statusbar;
pub mod trashview;
pub mod window;
