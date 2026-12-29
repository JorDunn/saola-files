//! File access and the pure data behind the views, from the library, plus
//! what only the app needs of the same kind: the desktop clipboard,
//! read-only copies of server files and the session state. iced-free, like the
//! library's `core/`; `ui/` may depend on `core/`, never the other way around.

pub use skidbladnir_explorer::core::*;

pub mod clipboard_interop;
pub mod open_copy;
pub mod state;
