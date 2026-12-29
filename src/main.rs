//! skidbladnir — the file manager for the Midgard desktop environment.
//!
//! Current scope (through Stage 10): the application shell (Stage 1), CLI
//! parsing and `files.toml` loading (Stage 2), real directory browsing
//! through a VFS `Backend` trait and a local backend, navigation chrome
//! and live updates (Stages 4–5), mime/icons/opening (Stage 6), the places
//! sidebar (Stage 7), copy/move/rename/new-folder/new-file with live
//! progress and conflict prompts (Stage 8), Trash (Stage 9), and now a
//! session undo stack plus foreign (Wayland) clipboard interop (Stage 10).
//!
//! This binary is a thin shell over the `skidbladnir` library crate
//! (`src/lib.rs`) — see that file's docs for why the split exists.

mod app;
// The library's test helper, compiled into the binary's tests as well.
#[cfg(test)]
#[path = "../explorer/src/test_dir.rs"]
mod test_dir;

use iced::{Size, window};
use midgard::{Theme, convert};

use app::{App, Service};
use skidbladnir::core::state;
use skidbladnir::{cli, config};

fn main() -> iced::Result {
    let invocation = match cli::parse(std::env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("skidbladnir: {message}\n\n{}", cli::USAGE);
            std::process::exit(2);
        }
    };
    let (args, service) = match invocation {
        cli::Invocation::Version => {
            println!("skidbladnir {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        cli::Invocation::Help => {
            println!("{}", cli::USAGE);
            return Ok(());
        }
        cli::Invocation::Run(args) => (args, false),
        cli::Invocation::Service(args) => (args, true),
    };

    let config_path = config::Config::resolve_path(args.config_dir.as_deref());
    let config = config::Config::load(config_path.as_deref());
    // Session state (window size, last folder, per-folder view settings):
    // loaded here because the window size is needed before iced starts.
    let state = state::Store::load(state::resolve_path());
    let window_size = state.state.window.map_or(Size::new(1100.0, 720.0), |w| {
        Size::new(w.width as f32, w.height as f32)
    });

    // `default_font` wants an owned `Font` up front, before any `App`
    // exists, so build a throwaway theme just for the font lookup. (The
    // `Box::leak` this implies is libmidgard's documented, once-per-load
    // exception — see libmidgard's convert.rs.)
    let ui_font = convert::ui_font(&Theme::classic(midgard::theme::Mode::Light));

    if service {
        // Started by D-Bus: no window until the request arrives. That needs
        // iced's `daemon`, because `application` always opens a window first.
        return iced::daemon(
            move || {
                Service::new(
                    config.clone(),
                    args.clone(),
                    state.clone(),
                    window_settings(window_size),
                )
            },
            Service::update,
            Service::view,
        )
        .theme(Service::theme)
        .style(Service::style)
        .subscription(Service::subscription)
        .title("Files")
        .default_font(ui_font)
        .run();
    }

    iced::application(
        move || App::new(config.clone(), args.clone(), state.clone()),
        App::update,
        App::view,
    )
    .theme(App::theme)
    // Transparent app background: without this, iced clears the surface
    // to the theme's ink background before drawing, and the window's
    // rounded corners render as square ink wedges (capture learned this
    // live — see ui/window.rs's module docs).
    .style(App::style)
    .subscription(App::subscription)
    .title("Files")
    .default_font(ui_font)
    .window(window_settings(window_size))
    .run()
}

/// The one window's settings, shared by an ordinary start and a start
/// through D-Bus.
fn window_settings(size: Size) -> window::Settings {
    window::Settings {
        size,
        // niri draws no decorations and Saola windows draw their own
        // header; there is no taskbar, so minimise must not exist.
        decorations: false,
        transparent: true,
        minimizable: false,
        // The app closes the window itself after flushing session state
        // (`app::session`'s module docs, "Closing").
        exit_on_close_request: false,
        platform_specific: window::settings::PlatformSpecific {
            // iced's own doc on this field: pick an app id matching the
            // .desktop file's basename and its Icon= key — so the desktop
            // entry is `resources/io.nodetwo.Midgard.Files.desktop` and its
            // icon is named `io.nodetwo.Midgard.Files`. This is deliberately
            // NOT the D-Bus name `io.nodetwo.Midgard.Files1` served in
            // `integration::dbus` — the trailing `1` there is interface
            // versioning (à la `org.freedesktop.FileManager1`), not part of
            // this identity.
            application_id: "io.nodetwo.Midgard.Files".to_string(),
            ..window::settings::PlatformSpecific::default()
        },
        min_size: Some(app::MIN_WINDOW_SIZE),
        ..window::Settings::default()
    }
}
