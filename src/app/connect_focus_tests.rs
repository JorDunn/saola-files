//! Where the keyboard is while the connect dialog is open (#282): a drawn
//! window that gets the click or the key, then text.

use iced::futures::channel::mpsc;
use iced::keyboard::{Modifiers, key::Named};
use iced::{Event, window};
use skidbladnir::core::remote::{AuthStage, ConnectEvent, HostKeyPrompt};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::keymap::Action;
use skidbladnir::ui::dialogs::connect::Phase;
use skidbladnir::ui::dirview;
use skidbladnir::{cli, config, core, tr};

use super::test_support::Screen;
use super::{App, KeyboardTarget, Message};

const SERVERS: &str = "[[server]]\nname = \"Alpha\"\nuri = \"sftp://me@alpha.invalid/\"\n";

fn window_with(contents: &str) -> Screen {
    let app = App::new(
        config::Config::parse(contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let mut screen = Screen::new(app, 1100.0, 720.0);
    screen.event(Event::Window(window::Event::Focused));
    screen
}

/// The dialog, opened by a click on the sidebar's button.
fn opened(contents: &str) -> Screen {
    let mut screen = window_with(contents);
    screen.click(&tr!("sidebar-connect"));
    assert!(screen.app.pending_connect.is_some(), "the dialog opened");
    screen
}

fn uri(screen: &Screen) -> &str {
    &screen
        .app
        .pending_connect
        .as_ref()
        .expect("open")
        .connect
        .uri
}

fn phase(screen: &Screen) -> &Phase {
    &screen
        .app
        .pending_connect
        .as_ref()
        .expect("open")
        .connect
        .phase
}

fn enter(screen: &mut Screen) {
    screen.press(Named::Enter, Modifiers::empty());
}

fn tab(screen: &mut Screen) {
    screen.press(Named::Tab, Modifiers::empty());
}

fn back_tab(screen: &mut Screen) {
    screen.press(Named::Tab, Modifiers::SHIFT);
}

/// Opens the dialog, types an address and sends it with Enter.
fn connecting(typed: &str) -> Screen {
    let mut screen = opened("");
    screen.type_text(typed);
    enter(&mut screen);
    assert!(matches!(phase(&screen), Phase::Connecting), "{typed}");
    screen
}

/// One event of the running attempt, as its subscription delivers it.
fn from_server(screen: &mut Screen, event: ConnectEvent) {
    let pending = screen.app.pending_connect.as_ref().expect("open");
    let id = pending.request.as_ref().expect("connecting").id;
    screen.update(Message::ConnectEvent(id, event));
    screen.draw_again();
}

fn ask_host_key(screen: &mut Screen) -> mpsc::Receiver<bool> {
    let (reply, answer) = mpsc::channel(1);
    let prompt = HostKeyPrompt {
        host: "alpha.invalid".to_owned(),
        port: 22,
        key_type: "ssh-ed25519".to_owned(),
        fingerprint: "SHA256:abc".to_owned(),
    };
    from_server(screen, ConnectEvent::HostKeyPrompt { prompt, reply });
    answer
}

fn ask_password(screen: &mut Screen) -> mpsc::Receiver<Option<String>> {
    let (reply, answer) = mpsc::channel(1);
    let stage = AuthStage::Password {
        user: "me".to_owned(),
    };
    from_server(screen, ConnectEvent::AuthPrompt { stage, reply });
    answer
}

#[test]
fn the_address_can_be_typed_as_soon_as_the_dialog_is_open() {
    let mut screen = opened("");
    screen.type_text("sftp://h/");
    assert_eq!(uri(&screen), "sftp://h/");
    enter(&mut screen);
    assert!(matches!(phase(&screen), Phase::Connecting));
}

#[test]
fn tab_goes_round_the_field_the_saved_servers_and_the_buttons() {
    let mut screen = opened(SERVERS);
    let field = screen.focused_bounds().expect("the field");
    let mut stops = vec![field];
    for _ in 0..3 {
        tab(&mut screen);
        stops.push(screen.focused_bounds().expect("a stop"));
    }
    // The field, the server, Cancel and Connect: four places, then round.
    for (i, a) in stops.iter().enumerate() {
        for b in &stops[i + 1..] {
            assert_ne!(a, b, "{stops:?}");
        }
    }
    tab(&mut screen);
    assert_eq!(screen.focused_bounds(), Some(field), "round to the field");
    for expected in stops.iter().rev() {
        back_tab(&mut screen);
        assert_eq!(screen.focused_bounds().as_ref(), Some(expected));
    }
    assert_eq!(uri(&screen), "", "Tab types nothing");
}

#[test]
fn a_saved_server_picked_with_the_keyboard_or_a_click_leaves_the_field_focused() {
    let mut screen = opened(SERVERS);
    let field = screen.focused_bounds();
    tab(&mut screen);
    enter(&mut screen);
    assert_eq!(uri(&screen), "sftp://me@alpha.invalid/");
    assert_eq!(screen.focused_bounds(), field);
    screen.type_text("x");
    assert_eq!(uri(&screen), "sftp://me@alpha.invalid/x");

    // By its address: the sidebar has the name too.
    let mut screen = opened(SERVERS);
    screen.click("sftp://me@alpha.invalid/");
    screen.type_text("x");
    assert_eq!(uri(&screen), "sftp://me@alpha.invalid/x");
}

#[test]
fn enter_on_the_buttons_presses_them() {
    let mut screen = opened("");
    screen.type_text("sftp://h/");
    tab(&mut screen);
    enter(&mut screen);
    assert!(screen.app.pending_connect.is_none(), "Cancel");

    let mut screen = opened("");
    screen.type_text("sftp://h/");
    back_tab(&mut screen);
    screen.press(Named::Space, Modifiers::empty());
    assert!(matches!(phase(&screen), Phase::Connecting), "Connect");
}

#[test]
fn enter_sends_no_empty_or_half_address() {
    for typed in ["", "  ", "sftp://", "sftp://me@"] {
        let mut screen = opened("");
        screen.type_text(typed);
        enter(&mut screen);
        assert!(matches!(phase(&screen), Phase::Entering), "{typed:?}");
        assert_eq!(uri(&screen), typed);
    }
}

#[test]
fn keys_do_not_reach_the_listing_before_the_field_has_the_focus() {
    let mut screen = window_with("");
    // Opened, and nothing the dialog asks for carried out yet.
    let focus = screen.app.open_connect_dialog(None, false);
    screen.press(Named::Delete, Modifiers::SHIFT);
    enter(&mut screen);
    screen.type_text("a");
    assert!(screen.app.pending_delete.is_none());
    assert_eq!(uri(&screen), "");
    screen.run(focus);
    assert!(matches!(phase(&screen), Phase::Entering));
}

#[test]
fn an_attempt_under_way_has_no_focus_and_tab_stays_out_of_the_window() {
    let mut screen = connecting("sftp://h/");
    assert_eq!(screen.focused_bounds(), None);
    tab(&mut screen);
    back_tab(&mut screen);
    assert_eq!(screen.focused_bounds(), None);

    // The same for an address from outside.
    let mut screen = window_with("");
    let task = screen.app.open_address(
        Location::parse("sftp://me@h.invalid/"),
        super::connect::Arrival::Open,
    );
    screen.run(task);
    screen.draw_again();
    assert_eq!(screen.focused_bounds(), None);
}

#[test]
fn the_host_key_question_starts_on_dont_trust() {
    let mut screen = connecting("sftp://h/");
    let mut answer = ask_host_key(&mut screen);
    assert!(screen.focused_bounds().is_some());
    enter(&mut screen);
    assert_eq!(answer.try_recv().ok(), Some(false));

    let mut screen = connecting("sftp://h/");
    let mut answer = ask_host_key(&mut screen);
    tab(&mut screen);
    enter(&mut screen);
    assert_eq!(answer.try_recv().ok(), Some(true));
    assert!(matches!(phase(&screen), Phase::Connecting));
    assert_eq!(screen.focused_bounds(), None);
}

#[test]
fn the_password_can_be_typed_as_soon_as_it_is_asked_for() {
    let mut screen = connecting("sftp://h/");
    let mut trusted = ask_host_key(&mut screen);
    tab(&mut screen);
    enter(&mut screen);
    assert_eq!(trusted.try_recv().ok(), Some(true));
    // Typed before the question: kept by nothing.
    screen.type_text("early");
    let mut answer = ask_password(&mut screen);
    screen.type_text("secret");
    enter(&mut screen);
    assert_eq!(answer.try_recv().ok(), Some(Some("secret".to_owned())));
}

#[test]
fn a_failed_attempt_has_close_focused() {
    let mut screen = connecting("sftp://h/");
    let _answer = ask_password(&mut screen);
    screen.type_text("wrong");
    enter(&mut screen);
    from_server(
        &mut screen,
        ConnectEvent::Failed(VfsError::PermissionDenied {
            location: "h".to_owned(),
        }),
    );
    assert!(screen.focused_bounds().is_some());
    enter(&mut screen);
    assert!(screen.app.pending_connect.is_none());
}

#[test]
fn an_address_that_is_no_server_leaves_close_focused() {
    let mut screen = opened("");
    screen.type_text("myhost");
    enter(&mut screen);
    assert!(matches!(phase(&screen), Phase::Failed(_)));
    assert!(screen.focused_bounds().is_some());
    enter(&mut screen);
    assert!(screen.app.pending_connect.is_none());
}

#[test]
fn a_dialog_drawn_above_keeps_the_keyboard() {
    let mut screen = window_with("");
    let request = dirview::BulkRenameRequest {
        dir: Location::local("/nonexistent/srv"),
        selected: vec!["a.txt".into(), "b.txt".into()],
        others: Vec::new(),
    };
    let task = screen.app.open_bulk_rename(request);
    screen.run(task);
    let field = screen.focused_field();
    assert!(field.is_some());
    let task = screen.app.open_address(
        Location::parse("sftp://me@h.invalid/"),
        super::connect::Arrival::Open,
    );
    screen.run(task);
    assert!(screen.app.pending_connect.is_some());
    assert_eq!(screen.focused_field(), field);
}

#[test]
fn cancel_gives_a_field_behind_its_focus_back() {
    let mut screen = window_with("");
    let id = screen.app.focused;
    screen.update(super::directory_message((
        id,
        dirview::Message::Action(Action::EditPath),
    )));
    let path = screen.focused_field();
    assert!(path.is_some());
    let task = screen.app.open_connect_dialog(None, false);
    screen.run(task);
    assert_ne!(screen.focused_field(), path);
    screen.press(Named::Escape, Modifiers::empty());
    assert!(screen.app.pending_connect.is_none());
    assert_eq!(screen.focused_field(), path);
}

#[test]
fn a_covered_dialog_sends_nothing() {
    let mut screen = opened("");
    screen.type_text("sftp://h/");
    let task = screen
        .app
        .ask_to_delete(vec![Location::local("/nonexistent/srv/b.txt")]);
    screen.run(task);
    screen.update(Message::Connect(
        skidbladnir::ui::dialogs::connect::Message::ConnectRequested,
    ));
    assert_eq!(screen.app.keyboard_target(), KeyboardTarget::ConfirmDelete);
    assert!(matches!(phase(&screen), Phase::Entering));
}

#[test]
fn the_focus_is_seen_on_paper_and_ink() {
    for surface in ["paper", "ink"] {
        let mut screen = opened(&format!("surface = \"{surface}\"\n{SERVERS}"));
        let mut pictures = vec![screen.drawn()];
        // The server, Cancel and Connect.
        for _ in 0..3 {
            tab(&mut screen);
            pictures.push(screen.drawn());
        }
        for (i, a) in pictures.iter().enumerate() {
            for b in &pictures[i + 1..] {
                assert!(a != b, "{surface}: two places look the same");
            }
        }
        let bounds = screen.focused_bounds().expect("Connect");
        let theme = &screen.app.theme;
        let ring = theme.ground(midgard::Chrome::Window).interaction.focus;
        let ring = midgard::ColorExt::into_iced(ring).into_rgba8();
        let has_ring = screen
            .pixels(bounds)
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3] == ring[..3]);
        assert!(has_ring, "{surface}: no ring round the focused button");
    }
}
