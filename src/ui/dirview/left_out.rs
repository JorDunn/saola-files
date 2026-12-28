//! Saying that the shown folder holds items that could not be read, so that
//! its rows are not taken for all there is (issue #225).

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Backend, Location, VfsError};

use super::Message;

/// A listing, and whether it left items out.
pub async fn list_marking(
    backend: &dyn Backend,
    location: &Location,
) -> (Result<Vec<FileEntry>, VfsError>, bool) {
    match backend.list_reporting_gaps(location).await {
        Ok((entries, left_out)) => (Ok(entries), left_out),
        Err(err) => (Err(err), false),
    }
}

/// `reading`, a message that brings a listing, marked if that listing left
/// items out.
pub fn marked(reading: Message, left_out: bool) -> Message {
    if left_out {
        Message::LeftOut(Box::new(reading))
    } else {
        reading
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use saola_theme::{Surface, Theme};

    use super::super::DirectoryView;
    use super::super::test_support::{config, file};
    use super::*;
    use crate::core::apps::AppsDb;
    use crate::core::mime::MimeDb;
    use crate::core::thumbs::ThumbCache;
    use crate::modules::local::LocalBackend;
    use crate::tr;

    fn home() -> Location {
        Location::local("/home")
    }

    fn partial(location: Location, entries: Vec<FileEntry>) -> Message {
        marked(Message::Listed(location, Ok(entries)), true)
    }

    fn says_it(view: &DirectoryView) -> bool {
        let theme = Theme::saola();
        let (mime, apps) = (MimeDb::default(), AppsDb::build(&[], &[]));
        let thumbs = ThumbCache::new(1);
        let drawn = view.view(&theme, Surface::Paper, &mime, &thumbs, &apps, false);
        iced_test::simulator(drawn)
            .find(tr!("dirview-left-out").as_str())
            .is_ok()
    }

    #[test]
    fn a_listing_with_gaps_is_said_under_the_rows_and_in_an_empty_folder() {
        for rows in [vec![file("a")], Vec::new()] {
            let mut view = DirectoryView::new(home(), &config());
            let _ = view.update(partial(home(), rows));
            assert!(says_it(&view));

            // Read completely again: nothing is said any more.
            let _ = view.update(Message::Listed(home(), Ok(vec![file("a")])));
            assert!(!says_it(&view));
        }
    }

    #[test]
    fn a_late_answer_about_another_folder_marks_nothing() {
        let mut view = DirectoryView::new(home(), &config());
        let _ = view.update(Message::Listed(home(), Ok(vec![file("a")])));
        let _ = view.update(partial(Location::local("/gone"), Vec::new()));
        assert!(!says_it(&view));
    }

    /// The reading that `load` sends, on a real folder.
    #[tokio::test]
    async fn a_folder_that_cannot_be_entered_is_read_as_left_out() {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-left-out-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"a").unwrap();
        let mode = |bits| {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o444);
        let may_enter = std::fs::metadata(root.join("a")).is_ok(); // root may

        let (result, left_out) = list_marking(&LocalBackend::new(), &Location::local(&root)).await;
        // Before any assertion, so that a failure leaves nothing behind.
        mode(0o755);
        std::fs::remove_dir_all(&root).unwrap();

        assert!(result.is_ok());
        assert_eq!(left_out, !may_enter);
    }
}
