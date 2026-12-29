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
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use futures::StreamExt as _;
    use iced::Task;
    use iced_test::runtime::{Action, task};

    use midgard::Theme;

    use super::super::DirectoryView;
    use super::super::test_support::{config, file};
    use super::*;
    use crate::core::apps::AppsDb;
    use crate::core::mime::MimeDb;
    use crate::core::thumbs::ThumbCache;
    use crate::modules::local::LocalBackend;
    use crate::options::View;
    use crate::tr;

    fn home() -> Location {
        Location::local("/home")
    }

    fn partial(location: Location, entries: Vec<FileEntry>) -> Message {
        marked(Message::Listed(location, Ok(entries)), true)
    }

    fn says_it(view: &DirectoryView) -> bool {
        let theme = Theme::classic(midgard::theme::Mode::Light);
        let (mime, apps) = (MimeDb::default(), AppsDb::build(&[], &[]));
        let thumbs = ThumbCache::new(1);
        let drawn = view.view(&theme, &mime, &thumbs, &apps, false, iced::Padding::ZERO);
        iced_test::simulator(drawn)
            .find(tr!("dirview-left-out").as_str())
            .is_ok()
    }

    #[test]
    fn a_listing_with_gaps_is_said_under_the_rows_and_in_an_empty_folder() {
        for mode in [View::List, View::Grid] {
            for rows in [vec![file("a")], Vec::new()] {
                let mut config = config();
                config.view = mode;
                let mut view = DirectoryView::new(home(), &config);
                let _ = view.update(partial(home(), rows));
                assert!(says_it(&view), "{mode:?}");

                // Read completely again: nothing is said any more.
                let _ = view.update(Message::Listed(home(), Ok(vec![file("a")])));
                assert!(!says_it(&view), "{mode:?}");
            }
        }
    }

    /// The free space is read again after any listing, partial ones too.
    #[test]
    fn a_partial_listing_counts_as_a_new_listing() {
        let mut view = DirectoryView::new(home(), &config());
        let before = view.refresh_epoch();
        let _ = view.update(partial(home(), vec![file("a")]));
        assert_ne!(view.refresh_epoch(), before);
    }

    /// A folder of mode 0444 holding one file, opened again and removed when
    /// the test ends. `None` for root, who may enter it all the same.
    struct Shut(PathBuf);

    impl Shut {
        fn new(label: &str) -> Option<Self> {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("skidbladnir-{label}-{}-{nanos}", std::process::id());
            let shut = Shut(std::env::temp_dir().join(name));
            std::fs::create_dir(&shut.0).unwrap();
            std::fs::write(shut.0.join("a"), b"a").unwrap();
            std::fs::set_permissions(&shut.0, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::metadata(shut.0.join("a")).is_err().then_some(shut)
        }
    }

    impl Drop for Shut {
        fn drop(&mut self) {
            let open = std::fs::Permissions::from_mode(0o755);
            let _ = std::fs::set_permissions(&self.0, open);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs `task` and hands the view what it answers.
    async fn run(view: &mut DirectoryView, reading: Task<Message>) {
        let mut stream = task::into_stream(reading).expect("a reading");
        while let Some(action) = stream.next().await {
            if let Action::Output(message) = action {
                let _ = view.update(message);
            }
        }
    }

    #[tokio::test]
    async fn loading_a_folder_that_cannot_be_entered_says_so() {
        let Some(shut) = Shut::new("load") else {
            return;
        };
        let mut view = DirectoryView::new(Location::local(&shut.0), &config());
        let reading = view.load();
        run(&mut view, reading).await;
        assert!(says_it(&view));
    }

    #[tokio::test]
    async fn starting_at_a_folder_that_cannot_be_entered_says_so() {
        let Some(shut) = Shut::new("target") else {
            return;
        };
        let target = OsString::from(&shut.0);
        let (mut view, reading) = DirectoryView::open_target(target, home(), &config());
        run(&mut view, reading).await;
        assert!(says_it(&view));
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
