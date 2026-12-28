//! What the notices say before and after an undo, and which folder they name.

use std::path::{Path, PathBuf};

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
    app.views[0].1 = ui::dirview::DirectoryView::new(Location::local(folder), &config);
    app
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
    assert_eq!(told(&app).as_deref(), Some("Renamed \"a\" in “docs”"));
    undo(&mut app).await;
    assert!(disk.docs().join("a").exists());
    assert_eq!(
        told(&app).as_deref(),
        Some("Undone: renamed \"a\" in “docs”")
    );
}

#[tokio::test]
async fn an_undo_after_the_notice_has_gone_says_what_was_undone() {
    let disk = Disk::new();
    let mut app = showing(&disk.docs());
    let _ = app.push_undo(disk.renamed("a", "b"));
    app.undo_toast = None;
    undo(&mut app).await;
    assert_eq!(told(&app).as_deref(), Some("Undone: renamed \"a\""));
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
    assert_eq!(
        told(&app).as_deref(),
        Some("Undone: renamed \"a\" in “docs”")
    );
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
    assert_eq!(told(&app).as_deref(), Some("Renamed \"c\""));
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
