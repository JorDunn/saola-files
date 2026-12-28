//! What the notices say before and after an undo, and which folder they name.

use std::path::{Path, PathBuf};

use iced::futures::StreamExt;
use skidbladnir::core::fs::move_record::{MoveRecord, MoveStep};
use skidbladnir::core::fs::ops;
use skidbladnir::core::fs::undo::UndoEntry;
use skidbladnir::core::vfs::Location;
use skidbladnir::{cli, config, core, ui};

use super::App;
use super::test_support::Screen;
use super::tests::settle;

/// A folder of its own with `docs` in it, removed when dropped.
struct Disk(PathBuf);

impl Disk {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-told-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("docs")).unwrap();
        Disk(root)
    }

    fn docs(&self) -> PathBuf {
        self.0.join("docs")
    }

    /// The entry for a rename in `docs`, with the renamed file there.
    fn renamed(&self, from: &str, to: &str) -> UndoEntry {
        std::fs::write(self.docs().join(to), b"").unwrap();
        UndoEntry::Rename {
            from: Location::local(self.docs().join(from)),
            to: Location::local(self.docs().join(to)),
        }
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An app that shows `folder`.
fn showing(folder: &Path) -> App {
    let config = config::Config::default();
    let mut app = App::new(
        config::Config::default(),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    app.views[0].1 =
        ui::dirview::DirectoryView::new(Location::local(folder), &config.view_options());
    app
}

/// Moves `sources` into `dest` on the real engine, as a paste does.
async fn paste_move(app: &mut App, sources: &[PathBuf], dest: &Path) {
    let sources = sources.iter().map(Location::local).collect();
    let _ = app.submit_paste_op(ops::OpKind::Move, sources, Location::local(dest));
    let mut events = ops::run(app.active_op.as_ref().expect("it started"));
    while let Some(event) = events.next().await {
        let task = app.handle_op_event(event);
        settle(app, task).await;
    }
}

fn told(app: &App) -> Option<String> {
    let toast = app.undo_toast.as_ref()?;
    Some(toast.sentence(app.folder_on_screen()))
}

async fn undo(app: &mut App) {
    let task = app.start_undo();
    settle(app, task).await;
}

#[tokio::test]
async fn the_notices_name_a_folder_that_is_not_on_screen() {
    let disk = Disk::new();
    let mut app = showing(&disk.0);
    let _ = app.push_undo(disk.renamed("a", "b"));
    assert_eq!(told(&app).as_deref(), Some("Renamed “a” in “docs”"));
    undo(&mut app).await;
    assert!(disk.docs().join("a").exists());
    assert_eq!(told(&app).as_deref(), Some("Undone: renamed “a” in “docs”"));
}

#[tokio::test]
async fn an_undo_after_the_notice_has_gone_says_what_was_undone() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    let _ = app.push_undo(disk.renamed("a", "b"));
    app.undo_toast = None;
    undo(&mut app).await;
    assert_eq!(told(&app).as_deref(), Some("Undone: renamed “a”"));
    assert!(
        app.undo_toast
            .as_ref()
            .is_some_and(|toast| toast.is_undone())
    );
}

/// The trash shows no folder, whichever one the view behind it is in.
#[tokio::test]
async fn a_folder_behind_the_trash_is_not_on_screen() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    app.trash_active = true;
    let _ = app.push_undo(disk.renamed("a", "b"));
    undo(&mut app).await;
    assert_eq!(told(&app).as_deref(), Some("Undone: renamed “a” in “docs”"));
}

/// The failure notice says what happened; nothing says it was undone.
#[tokio::test]
async fn an_undo_that_fails_is_not_said_to_be_done() {
    let disk = Disk::new();
    let mut app = showing(&disk.0);
    let _ = app.push_undo(disk.renamed("a", "b"));
    std::fs::write(disk.docs().join("a"), b"in the way").unwrap();
    undo(&mut app).await;
    assert!(app.error_notice.is_showing());
    assert_eq!(told(&app), None);
}

#[tokio::test]
async fn a_newer_offer_is_not_replaced_by_what_was_undone() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    let _ = app.push_undo(disk.renamed("a", "b"));
    let task = app.start_undo();
    let _ = app.push_undo(disk.renamed("c", "d"));
    settle(&mut app, task).await;
    assert_eq!(told(&app).as_deref(), Some("Renamed “c”"));
}

#[tokio::test]
async fn the_notice_after_an_undo_is_drawn_without_an_undo_button() {
    let disk = Disk::new();
    let mut app = showing(&disk.0);
    let _ = app.push_undo(disk.renamed("a", "b"));
    undo(&mut app).await;
    let mut screen = Screen::new(app, 800.0, 600.0);
    assert_eq!(screen.texts_starting("Undone: renamed").len(), 1);
    assert!(
        screen
            .texts_starting("Undo")
            .iter()
            .all(|(_, text)| text != "Undo")
    );
}

/// `a` was copied to another disk, so the Move can't all be taken back. The
/// older offer goes too: it is not this Move's.
#[tokio::test]
async fn a_move_to_another_disk_makes_no_offer_and_ends_an_older_one() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    let _ = app.push_undo(disk.renamed("old", "new"));
    let at = |name: &str| Location::local(disk.0.join(name));
    let mut record = MoveRecord::of_renames([(at("near"), at("docs/near"))]);
    record.push(MoveStep::Copied {
        from: at("a"),
        to: at("docs/a"),
    });
    record.end_item(at("a"));
    std::fs::write(disk.docs().join("near"), b"").unwrap();
    let _ = app.push_undo(UndoEntry::Move(record));
    assert_eq!(told(&app), None);
    undo(&mut app).await;
    assert!(app.error_notice.is_showing());
    assert!(disk.0.join("near").exists());
    assert!(disk.docs().join("new").exists(), "the older step waits");
    assert_eq!(told(&app), None);
}

#[tokio::test]
async fn a_merged_empty_folder_is_said_to_be_in_its_destination() {
    let disk = Disk::new();
    for folder in ["d", "docs/d"] {
        std::fs::create_dir(disk.0.join(folder)).unwrap();
    }
    let mut app = showing(&disk.0);
    paste_move(&mut app, &[disk.0.join("d")], &disk.docs()).await;
    assert_eq!(told(&app).as_deref(), Some("Moved “d” to “docs”"));
}

#[tokio::test]
async fn a_paste_through_a_link_names_the_folder_that_was_pasted_into() {
    let disk = Disk::new();
    std::os::unix::fs::symlink(disk.docs(), disk.0.join("shortcut")).unwrap();
    std::fs::write(disk.0.join("a"), b"").unwrap();
    let mut app = showing(&disk.0);
    paste_move(&mut app, &[disk.0.join("a")], &disk.0.join("shortcut")).await;
    assert_eq!(told(&app).as_deref(), Some("Moved “a” to “shortcut”"));
    for shown in ["shortcut", "docs"] {
        app.views[0].1 = showing(&disk.0.join(shown)).views.remove(0).1;
        assert_eq!(told(&app).as_deref(), Some("Moved “a”"), "{shown}");
    }
}

/// The item was picked in the folder around the destination, reached through
/// a link. The destination seen by way of that link is the destination.
#[tokio::test]
async fn a_destination_seen_through_the_link_the_item_came_by_goes_unsaid() {
    let disk = Disk::new();
    std::fs::write(disk.0.join("a"), b"").unwrap();
    let link = disk.0.join("shortcut");
    std::os::unix::fs::symlink(&disk.0, &link).unwrap();
    let mut app = showing(&link);
    paste_move(&mut app, &[link.join("a")], &disk.docs()).await;
    app.views[0].1 = showing(&link.join("docs")).views.remove(0).1;
    assert_eq!(told(&app).as_deref(), Some("Moved “a”"));
}

#[tokio::test]
async fn the_drawn_notice_leaves_out_the_folder_on_screen() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    let _ = app.push_undo(disk.renamed("a", "b"));
    let mut screen = Screen::new(app, 800.0, 600.0);
    let drawn = screen.texts_starting("Renamed");
    let drawn: Vec<_> = drawn.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(drawn, ["Renamed “a”"]);
}
