//! The file list and the Trash view in narrow windows: what gives way, and
//! that nothing is cut off, runs into its neighbour or jumps on resize.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use iced::{Rectangle, mouse};

use midgard::convert;
use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::trash::{self, TrashedItem};
use skidbladnir::core::vfs::Location;
use skidbladnir::keymap::Action as Key;
use skidbladnir::ui::fitted_line::natural_width;
use skidbladnir::ui::{dirview, display_name, trashview};
use skidbladnir::{cli, config, core, tr};

use super::test_support::Screen;
use super::{App, Message, directory_message, directory_task};

const NARROW: f32 = 420.0;
const MIDDLE: f32 = 640.0;
const WIDE: f32 = 1100.0;
const HEIGHT: f32 = 720.0;

const DATE: &str = "2026-12-28 10:30";

/// A folder of the test's own, removed when it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("skidbladnir-narrow-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&root).expect("scratch folder");
        Scratch(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app(view: &str) -> App {
    App::new(
        config::Config::parse(&format!("view = \"{view}\"\n")).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0
}

/// The old paths of the items in the trash of these tests: a usual one, one on
/// another disk, one whose old path no record says, wide letters,
/// right-to-left letters, a name that is not text and a line break.
fn old_paths() -> Vec<PathBuf> {
    vec![
        "/home/someone/Documents/notes.txt".into(),
        "/run/media/someone/Backup disk of the whole family/photographs/2026/holiday-in-the-mountains/quarterly-report-final-revision.pdf".into(),
        "orphan-without-a-record".into(),
        "/home/someone/mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm.WWW".into(),
        "/home/someone/מסמכים/דוח רבעוני סופי לשנת הכספים.txt".into(),
        PathBuf::from(OsString::from_vec(b"/home/someone/broken-\xff\xfe-name".to_vec())),
        "/home/someone/first line\nsecond line".into(),
    ]
}

/// What the view shows for `path`: its name and the whole path.
fn labels(path: &Path) -> (String, String) {
    let name = path.file_name().unwrap_or(path.as_os_str());
    (
        display_name::readable(name),
        display_name::readable(path.as_os_str()),
    )
}

/// Each line shown on one line is as wide as its words are drawn, or wider:
/// none is squeezed, with its end under the next column or out of sight.
fn assert_unsqueezed(app: &App, texts: &[(Rectangle, String)], when: &str) {
    let t = &app.theme;
    for (bounds, text) in texts.iter().filter(|(bounds, _)| bounds.height < 20.0) {
        let (size, font) = if text.starts_with('/') {
            (t.typography.roles.secondary.size, convert::mono_font(t))
        } else if text.starts_with("mmm") {
            (t.typography.roles.body.size, convert::ui_font(t))
        } else {
            continue;
        };
        let drawn = natural_width(text, size, font);
        assert!(
            drawn <= bounds.width + 0.5,
            "{when}: {text:?} is {drawn} px in {bounds:?}"
        );
    }
}

fn trash_screen(folder: &Path, width: f32) -> Screen {
    // One item of a trash of the test's own lends its id to all of them.
    let home = folder.join("Trash");
    for dir in ["files", "info"] {
        std::fs::create_dir_all(home.join(dir)).expect("a trash folder");
    }
    std::fs::write(home.join("files/a.txt"), b"x").expect("a file");
    std::fs::write(
        home.join("info/a.txt.trashinfo"),
        "[Trash Info]\nPath=/a.txt\nDeletionDate=2026-12-28T10:30:00\n",
    )
    .expect("its record");
    let id = trash::list_from(&home).expect("listed").remove(0).id;
    let items: Vec<TrashedItem> = old_paths()
        .into_iter()
        .map(|original_path| TrashedItem {
            id: id.clone(),
            original_path,
            deletion_date: "2026-12-28T10:30:00".to_owned(),
            kind: EntryKind::File,
            is_symlink: false,
            size: 1,
        })
        .collect();
    let mut app = app("list");
    app.trash_active = true;
    let _ = app.update(Message::Trash(trashview::Message::Loaded(Ok(items))));
    // Tall enough that every item is laid out on screen.
    Screen::new(app, width, 2400.0)
}

fn overlap(a: Rectangle, b: Rectangle) -> bool {
    a.intersection(&b)
        .is_some_and(|both| both.width > 0.5 && both.height > 0.5)
}

/// The texts of the Trash list: everything to the right of the sidebar and
/// inside the list, in drawing order.
fn listed_texts(screen: &mut Screen) -> (Rectangle, Vec<(Rectangle, String)>) {
    let list = *screen.scroll_bounds().last().expect("the list");
    let texts = screen
        .texts_starting("")
        .into_iter()
        .filter(|(bounds, _)| bounds.y >= list.y && bounds.x >= list.x)
        .collect();
    (list, texts)
}

/// Every text of the list is inside it and clear of every other one.
fn assert_apart(screen: &mut Screen, when: &str) {
    let (list, texts) = listed_texts(screen);
    for (n, (bounds, text)) in texts.iter().enumerate() {
        assert!(
            bounds.x + bounds.width <= list.x + list.width + 0.5,
            "{when}: {text:?} at {bounds:?} leaves the list {list:?}"
        );
        for (other, content) in &texts[n + 1..] {
            assert!(
                !overlap(*bounds, *other),
                "{when}: {text:?} at {bounds:?} runs into {content:?} at {other:?}"
            );
        }
    }
}

#[test]
fn a_narrow_trash_shows_every_name_path_date_and_restore_whole() {
    for width in [NARROW, MIDDLE] {
        let folder = Scratch::new();
        let mut screen = trash_screen(&folder.0, width);
        let when = format!("{width}");
        assert_apart(&mut screen, &when);
        let (_, texts) = listed_texts(&mut screen);
        let count = |wanted: &str| texts.iter().filter(|(_, text)| text == wanted).count();
        for path in old_paths() {
            let (name, whole) = labels(&path);
            let each = if name == whole { 2 } else { 1 };
            assert_eq!(count(&name), each, "{when}: the name {name:?} in {texts:?}");
            assert_eq!(count(&whole), each, "{when}: the path {whole:?}");
        }
        assert_eq!(count(DATE), old_paths().len(), "{when}: the dates");
        let restores: Vec<_> = texts
            .iter()
            .filter(|(_, text)| *text == tr!("trash-restore"))
            .collect();
        assert_eq!(restores.len(), old_paths().len(), "{when}: the buttons");
        for (bounds, _) in &restores {
            // One line, at its own width.
            assert!(
                bounds.height < 30.0 && bounds.width > 30.0,
                "{when}: {bounds:?}"
            );
        }
    }
}

#[test]
fn restore_can_be_clicked_in_a_narrow_trash() {
    let folder = Scratch::new();
    let mut screen = trash_screen(&folder.0, NARROW);
    let (_, texts) = listed_texts(&mut screen);
    for (bounds, _) in texts.iter().filter(|(_, t)| *t == tr!("trash-restore")) {
        screen.move_to(bounds.center());
        let sent = screen.messages_of_a_click();
        assert!(
            matches!(
                sent[..],
                [Message::Trash(trashview::Message::RestoreRequested(_))]
            ),
            "{sent:?}"
        );
        screen.event(iced::Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )));
    }
}

#[test]
fn a_long_path_stays_off_the_date_in_a_wide_trash() {
    for width in [800.0, 900.0, WIDE] {
        let folder = Scratch::new();
        let mut screen = trash_screen(&folder.0, width);
        let when = format!("{width}");
        assert_apart(&mut screen, &when);
        let (list, texts) = listed_texts(&mut screen);
        let long = labels(&old_paths()[1]).1;
        let shown = texts
            .iter()
            .find(|(_, text)| text.starts_with("/run/media"))
            .expect("the long path");
        assert!(
            shown.1.ends_with('…') && shown.1 != long,
            "{when}: {shown:?}"
        );
        // The date and the button stay in their columns at the end.
        let date = texts.iter().find(|(_, text)| text == DATE).expect("a date");
        assert!(
            (list.x + list.width - date.0.x - (8.0 + 104.0 + 8.0 + 168.0)).abs() < 0.5,
            "{when}: the date is at {:?} in {list:?}",
            date.0
        );
        assert!(
            shown.0.x + shown.0.width <= date.0.x + 0.5,
            "{when}: {shown:?}"
        );
        assert_unsqueezed(&screen.app, &texts, &when);
    }
}

/// One pixel at a time through both changes of the row's layout: nothing
/// runs into its neighbour and every item keeps its Restore.
#[test]
fn a_trash_row_holds_together_at_every_width() {
    let folder = Scratch::new();
    let mut screen = trash_screen(&folder.0, 360.0);
    for width in 360..=900 {
        screen.resize(width as f32, 2400.0);
        assert_apart(&mut screen, &width.to_string());
        let (_, texts) = listed_texts(&mut screen);
        let restores = texts.iter().filter(|(_, t)| *t == tr!("trash-restore"));
        assert_eq!(restores.count(), old_paths().len(), "{width}");
    }
}

// ── the list view ────────────────────────────────────────────────────────

const USUAL: &str = "holidays.txt";
const WIDE_LETTERS: &str =
    "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm.WWW";

fn list_screen(folder: &Path, width: f32) -> Screen {
    let entries = [USUAL, WIDE_LETTERS]
        .iter()
        .map(|name| {
            std::fs::write(folder.join(name), b"x").expect("a file");
            FileEntry {
                name: (*name).into(),
                kind: EntryKind::File,
                size: 1_048_000,
                modified: Some(std::time::SystemTime::now()),
                is_symlink: false,
                mode: None,
            }
        })
        .collect();
    let mut app = app("list");
    let id = app.focused;
    let _ = app.update(directory_message((
        id,
        dirview::Message::TargetResolved(Location::local(folder), None, Ok(entries)),
    )));
    Screen::new(app, width, HEIGHT)
}

fn send(screen: &mut Screen, message: dirview::Message) {
    let id = screen.app.focused;
    screen.update(directory_message((id, message)));
}

fn rename(screen: &mut Screen, n: usize) {
    send(screen, dirview::Message::RowClicked(n));
    let view = screen.app.focused_view().expect("a view");
    let show = view.show_cursor();
    screen.run(directory_task(screen.app.focused, show));
    screen.draw_again();
    send(screen, dirview::Message::Action(Key::Rename));
    screen.draw_again();
}

/// The listing is the last scrollable.
fn listing(screen: &mut Screen) -> Rectangle {
    *screen.scroll_bounds().last().expect("a listing")
}

/// Whether the column headed `id` shows.
fn headed(screen: &mut Screen, id: &str) -> bool {
    let listing = listing(screen);
    screen
        .texts_starting(id)
        .iter()
        .any(|(bounds, text)| text == id && bounds.x >= listing.x)
}

fn columns_shown(screen: &mut Screen) -> (bool, bool) {
    (
        headed(screen, &tr!("dirview-column-size")),
        headed(screen, &tr!("dirview-column-modified")),
    )
}

#[test]
fn the_date_column_gives_way_first_and_then_the_size() {
    for (width, shown) in [
        (NARROW, (false, false)),
        (MIDDLE, (true, false)),
        (WIDE, (true, true)),
    ] {
        let folder = Scratch::new();
        let mut screen = list_screen(&folder.0, width);
        assert_eq!(columns_shown(&mut screen), shown, "{width}");
    }
}

#[test]
fn a_narrow_list_row_and_its_field_have_room_for_the_name() {
    for width in [NARROW, MIDDLE, WIDE] {
        let folder = Scratch::new();
        let mut screen = list_screen(&folder.0, width);
        let list = listing(&mut screen);
        let usual = screen.texts_starting("holiday").pop().expect("a name");
        // Whole wherever the fonts in use leave it room: with none at all,
        // the fallback face is twice as wide.
        let t = &screen.app.theme;
        let drawn = natural_width(USUAL, t.typography.roles.body.size, convert::ui_font(t));
        assert!(
            usual.1 == USUAL || (drawn > 140.0 && usual.1.ends_with('…')),
            "{width}: {usual:?}"
        );
        let names = screen.texts_starting("mmm");
        assert_unsqueezed(&screen.app, &names, &width.to_string());
        let wide = names.into_iter().next().expect("the other name");
        assert!(wide.1.ends_with('…'), "{width}: {wide:?}");
        assert!(
            wide.0.x + wide.0.width <= list.x + list.width + 0.5,
            "{width}: {wide:?} leaves {list:?}"
        );
        if let Some((size, _)) = screen.texts_starting("1023").pop() {
            assert!(wide.0.x + wide.0.width <= size.x + 0.5, "{width}: {wide:?}");
        }
        rename(&mut screen, 0);
        let field = screen
            .field_bounds(dirview::RENAME_INPUT_ID)
            .expect("a field");
        assert!(field.width >= 140.0, "{width}: the field is {field:?}");
    }
}

/// One pixel at a time: a column that has gone or come stays so, and the name
/// field never gets narrower as the window gets wider.
#[test]
fn widening_a_list_never_narrows_the_name_or_takes_a_column_back() {
    let folder = Scratch::new();
    let mut screen = list_screen(&folder.0, 360.0);
    rename(&mut screen, 0);
    let (mut field, mut shown) = (0.0_f32, (false, false));
    for width in 360..=1200 {
        screen.resize(width as f32, HEIGHT);
        let now = screen
            .field_bounds(dirview::RENAME_INPUT_ID)
            .expect("a field")
            .width;
        let columns = columns_shown(&mut screen);
        assert!(now >= field - 0.01, "{width}: {now} after {field}");
        assert!(
            columns.0 >= shown.0 && columns.1 >= shown.1,
            "{width}: {columns:?} after {shown:?}"
        );
        // The open field stays the one that takes the typing.
        assert_eq!(
            screen.focused_field(),
            Some(dirview::RENAME_INPUT_ID.into()),
            "{width}"
        );
        (field, shown) = (now, columns);
    }
    assert_eq!(shown, (true, true));
    // As wide windows were: the whole row less the two fixed columns.
    let list = listing(&mut screen);
    let taken = 8.0 + 16.0 + 8.0 + 84.0 + 168.0 + 8.0;
    assert!(
        (field - (list.width - taken)).abs() < 0.5,
        "{field} in {list:?}"
    );
}
