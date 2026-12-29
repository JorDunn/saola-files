//! The UI layer: the directory view, the navigation toolbar and breadcrumbs,
//! the places sidebar, the explorer that composes them, and the widgets they
//! are made of. No windows and no dialogs: those are the host's.
//!
//! Layering rule (see AGENTS.md): `ui/` may import `core/`, never the other
//! way around.

pub mod anchored;
pub mod breadcrumbs;
pub mod dirview;
pub mod display_name;
pub mod explorer;
pub mod fitted_line;
pub mod header;
mod held_field;
pub mod layers;
pub mod menu_placement;
pub mod menus;
pub mod right_click;
pub mod sidebar;
mod toolbar_layout;
