//! What the rename field shows for the characters of a name that can't be
//! seen, or that would break the field: a line break would make two cut lines
//! of it, and a direction override would show `gnp.exe` as `exe.png`.
//!
//! The field holds one visible character for each, so it reads as the row
//! does, and [`StandIns::real`] puts the real ones back: a name that is not
//! edited there keeps them exactly. Each kind of hidden character has its own
//! stand-in, so it survives being cut and pasted within the field, and
//! deleting the stand-in deletes the character.

use crate::ui::display_name;

/// The stand-ins, first choice first: the mark a row draws, then circled
/// numbers for a name with more than one kind of hidden character.
fn choices() -> impl Iterator<Item = char> {
    std::iter::once('\u{FFFD}').chain('\u{2460}'..='\u{2473}')
}

/// Which character each stand-in in the field is for.
#[derive(Debug, Clone, Default)]
pub(super) struct StandIns {
    /// (stand-in, real character)
    pairs: Vec<(char, char)>,
}

impl StandIns {
    /// `real` as the field is to show it.
    ///
    /// A stand-in is never a character that `real` itself holds. With more
    /// kinds of hidden characters than there are stand-ins, the last ones stay
    /// as they are: unseen, but not lost.
    pub(super) fn show(&mut self, real: &str) -> String {
        display_name::marked(real)
            .map(|(c, hidden)| if hidden { self.stand_in(c, real) } else { c })
            .collect()
    }

    fn stand_in(&mut self, c: char, real: &str) -> char {
        if let Some((shown, _)) = self.pairs.iter().find(|(_, hidden)| *hidden == c) {
            return *shown;
        }
        let taken = |shown: char| self.pairs.iter().any(|(used, _)| *used == shown);
        match choices().find(|shown| !taken(*shown) && !real.contains(*shown)) {
            Some(shown) => {
                self.pairs.push((shown, c));
                shown
            }
            None => c,
        }
    }

    /// What `shown`, a text of the field, stands for.
    pub(super) fn real(&self, shown: &str) -> String {
        shown
            .chars()
            .map(|c| {
                let pair = self.pairs.iter().find(|(stand_in, _)| *stand_in == c);
                pair.map_or(c, |(_, real)| *real)
            })
            .collect()
    }

    /// Whether `shown` holds any stand-in.
    pub(super) fn are_in(&self, shown: &str) -> bool {
        shown
            .chars()
            .any(|c| self.pairs.iter().any(|(stand_in, _)| *stand_in == c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_shown_has_one_line_and_gives_the_name_back() {
        for name in [
            "line\nbreak.txt",
            "c \u{202E}gnp.exe",
            "a\r\n\u{2028}b\t",
            "in\u{200B}voice.pdf",
            "\u{FFFD}\n\u{2460}\u{202E}",
        ] {
            let mut stand_ins = StandIns::default();
            let shown = stand_ins.show(name);
            assert!(
                display_name::marked(&shown).all(|(_, hidden)| !hidden),
                "{shown:?}"
            );
            assert_eq!(shown.chars().count(), name.chars().count(), "{name:?}");
            assert_eq!(stand_ins.real(&shown), name);
        }
    }

    #[test]
    fn a_name_with_nothing_hidden_is_shown_as_it_is() {
        for name in ["a b.txt", "דוח\u{200F}.pdf", "می\u{200C}خواهم", "①.txt"] {
            let mut stand_ins = StandIns::default();
            assert_eq!(stand_ins.show(name), name);
            assert!(!stand_ins.are_in(name), "{name:?}");
        }
    }

    #[test]
    fn each_kind_keeps_its_own_stand_in() {
        let mut stand_ins = StandIns::default();
        assert_eq!(stand_ins.show("a\nb\tc\n"), "a\u{FFFD}b\u{2460}c\u{FFFD}");
        // Moved about in the field, each is still what it was.
        assert_eq!(stand_ins.real("\u{2460}c\u{FFFD}a"), "\tc\na");
    }

    #[test]
    fn hidden_characters_past_the_last_stand_in_are_kept() {
        let name: String = ('\u{E0020}'..'\u{E0060}').collect();
        let mut stand_ins = StandIns::default();
        let shown = stand_ins.show(&name);
        assert_eq!(stand_ins.real(&shown), name);
    }
}
