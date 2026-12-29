//! What the rename field shows for the characters of a name that can't be
//! seen, or that would break the field: a line break would make two cut lines
//! of it, and a direction override would show `gnp.exe` as `exe.png`.
//!
//! The field holds the mark a row draws, `�`, for each, and remembers by its
//! place which character it is. What a mark is for follows the edits, not the
//! text: it stays with a `�` that has stood where it was, and nothing typed
//! or pasted ever stands for a hidden character. A field gives only its whole
//! new text, so what stayed at the front and at the end is what is taken to
//! have stayed. Where that leaves open which of two `�` is the old one,
//! [`StandIns::real`] has no name to give, and the rename is refused.

use crate::ui::display_name;

/// Stands in the field for a hidden character.
const MARK: char = '\u{FFFD}';

/// What one character of the field is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Itself.
    Plain,
    /// The mark of this hidden character.
    Hidden(char),
    /// A `�` that may be a mark or may be itself.
    Unknown,
}

/// What each character of the field is, in order.
#[derive(Debug, Clone, Default)]
pub(super) struct StandIns {
    sources: Vec<Source>,
}

impl StandIns {
    /// The field's first text for the name `real`, and what it stands for.
    pub(super) fn open(real: &str) -> (Self, String) {
        Self::judge(real.chars().map(|c| (c, Source::Plain)))
    }

    /// Marks what can't be seen among `text`, whose characters are what
    /// `text` says beside each. A mark that is no longer needed, such as a
    /// direction mark once a Hebrew letter is typed, gives its character back.
    fn judge(text: impl Iterator<Item = (char, Source)>) -> (Self, String) {
        let (real, sources): (String, Vec<Source>) = text
            .map(|(c, source)| match source {
                Source::Hidden(hidden) => (hidden, source),
                _ => (c, source),
            })
            .unzip();
        let (shown, sources) = display_name::marked(&real)
            .zip(sources)
            .map(|((c, hidden), source)| match source {
                Source::Unknown => (MARK, source),
                _ if hidden => (MARK, Source::Hidden(c)),
                _ => (c, Source::Plain),
            })
            .unzip();
        (StandIns { sources }, shown)
    }

    /// Takes the field's change from `before` to `after`, and returns what it
    /// is to show now. `pasted` says that something was put in, even where
    /// the text reads as if characters had only gone.
    pub(super) fn edit(&mut self, before: &str, after: &str, pasted: bool) -> String {
        let old: Vec<char> = before.chars().collect();
        let new: Vec<char> = after.chars().collect();
        let front = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let back = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        // How much of the old text stayed. What was pasted is new.
        let room = new.len().saturating_sub(usize::from(pasted));
        let stayed = (front + back).min(old.len()).min(room);
        let source = |at: usize| self.sources.get(at).copied().unwrap_or(Source::Plain);
        // Each way of splitting what stayed into a front and a back says what
        // stands at a place. Where they differ, it can't be known.
        let first = stayed.saturating_sub(back);
        let last = front.min(stayed);
        let sources: Vec<Source> = (0..new.len())
            .map(|at| {
                let split = |head: usize| {
                    let tail = stayed - head;
                    if at < head {
                        source(at)
                    } else if at >= new.len() - tail {
                        source(old.len() - (new.len() - at))
                    } else {
                        Source::Plain
                    }
                };
                // A place changes its answer only where the front or the
                // back reaches it, so these splits hold every answer.
                let tail_from = (stayed + at + 1).saturating_sub(new.len());
                [
                    first,
                    last,
                    at,
                    at + 1,
                    tail_from,
                    tail_from.saturating_sub(1),
                ]
                .into_iter()
                .map(|head| split(head.clamp(first, last)))
                .reduce(|a, b| if a == b { a } else { Source::Unknown })
                .unwrap_or(Source::Plain)
            })
            .collect();
        let (next, shown) = Self::judge(new.into_iter().zip(sources));
        *self = next;
        shown
    }

    /// The name that `shown`, a part of the field's text from its character
    /// `skipped` on, stands for. `None` if a `�` in it may or may not be a
    /// mark.
    pub(super) fn real(&self, shown: &str, skipped: usize) -> Option<String> {
        shown
            .chars()
            .enumerate()
            .map(|(at, c)| match self.sources.get(skipped + at) {
                Some(Source::Hidden(hidden)) => Some(*hidden),
                Some(Source::Unknown) => None,
                _ => Some(c),
            })
            .collect()
    }

    /// Whether the field holds a mark.
    pub(super) fn has_marks(&self) -> bool {
        self.sources.iter().any(|source| *source != Source::Plain)
    }

    /// Whether `shown`, the field's text, holds a `�` that is only itself.
    pub(super) fn has_plain_sign(&self, shown: &str) -> bool {
        shown
            .chars()
            .enumerate()
            .any(|(at, c)| c == MARK && matches!(self.sources.get(at), None | Some(Source::Plain)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real(stand_ins: &StandIns, shown: &str) -> Option<String> {
        stand_ins.real(shown, 0)
    }

    /// The field of `name` changed to each text in turn, and the name that it
    /// then stands for.
    fn typed(name: &str, changes: &[(&str, bool)]) -> Option<String> {
        let (mut stand_ins, mut shown) = StandIns::open(name);
        for (after, pasted) in changes {
            shown = stand_ins.edit(&shown, after, *pasted);
        }
        real(&stand_ins, &shown)
    }

    #[test]
    fn what_is_shown_has_one_line_and_gives_the_name_back() {
        for name in [
            "line\nbreak.txt",
            "c \u{202E}gnp.exe",
            "a\r\n\u{2028}b\t",
            "in\u{200B}voice.pdf",
            "\u{FFFD}\n\u{2460}\u{202E}",
        ] {
            let (stand_ins, shown) = StandIns::open(name);
            assert!(
                display_name::marked(&shown).all(|(_, hidden)| !hidden),
                "{shown:?}"
            );
            assert_eq!(shown.chars().count(), name.chars().count(), "{name:?}");
            assert_eq!(real(&stand_ins, &shown).as_deref(), Some(name));
        }
    }

    #[test]
    fn a_name_with_nothing_hidden_is_shown_as_it_is() {
        for name in ["a b.txt", "דוח\u{200F}.pdf", "می\u{200C}خواهم", "①.txt"] {
            let (stand_ins, shown) = StandIns::open(name);
            assert_eq!(shown, name);
            assert!(!stand_ins.has_marks(), "{name:?}");
        }
    }

    #[test]
    fn a_mark_that_stayed_is_still_its_character() {
        // Typed before, after and beside it, and what is around it changed.
        for (after, name) in [
            ("xa\u{FFFD}b", "xa\nb"),
            ("a\u{FFFD}bx", "a\nbx"),
            ("ax\u{FFFD}b", "ax\nb"),
            ("a\u{FFFD}xb", "a\nxb"),
            ("z\u{FFFD}b", "z\nb"),
            ("\u{FFFD}b", "\nb"),
            ("a\u{FFFD}", "a\n"),
        ] {
            let got = typed("a\nb", &[(after, false)]);
            assert_eq!(got.as_deref(), Some(name), "{after:?}");
        }
    }

    #[test]
    fn nothing_typed_or_pasted_stands_for_a_hidden_character() {
        let name = "c \u{202E}gnp.exe";
        for changes in [
            // Pasted over everything, with a real U+FFFD.
            &[("Jos\u{FFFD}.pdf", true)][..],
            // Deleted and typed again.
            &[("c gnp.exe", false), ("c \u{FFFD}gnp.exe", false)],
            // Cut and pasted back elsewhere.
            &[("c gnp.exe", false), ("c gnp\u{FFFD}.exe", true)],
            // All selected and typed anew.
            &[
                ("r", false),
                ("report ", false),
                ("report \u{FFFD}.pdf", true),
            ],
            &[("", false), ("\u{FFFD}", true)],
        ] {
            let shown = changes.last().map(|(after, _)| (*after).to_owned());
            assert_eq!(typed(name, changes), shown, "{changes:?}");
        }
        // Pasted over everything where only the mark was left to match.
        assert_eq!(
            typed("a\n", &[("\u{FFFD}", true)]).as_deref(),
            Some("\u{FFFD}")
        );
        assert_eq!(
            typed("a\nb\tc", &[("\u{2460} intro.txt", true)]).as_deref(),
            Some("\u{2460} intro.txt")
        );
        assert_eq!(
            typed(
                "plain.txt",
                &[("a\u{200B}b", true), ("ab", false), ("x\u{FFFD}y", true)]
            )
            .as_deref(),
            Some("x\u{FFFD}y")
        );
    }

    #[test]
    fn a_hidden_character_that_is_pasted_is_marked_and_kept() {
        let (mut stand_ins, shown) = StandIns::open("ab");
        let shown = stand_ins.edit(&shown, "a\u{202D}b", true);
        assert_eq!(shown, "a\u{FFFD}b");
        assert_eq!(real(&stand_ins, &shown).as_deref(), Some("a\u{202D}b"));
    }

    #[test]
    fn one_of_two_equal_marks_can_go() {
        for (name, after, left) in [
            ("a\n\nb", "a\u{FFFD}b", "a\nb"),
            ("\na\n", "\u{FFFD}a", "\na"),
            ("\na\n", "a\u{FFFD}", "a\n"),
        ] {
            let got = typed(name, &[(after, false)]);
            assert_eq!(got.as_deref(), Some(left), "{name:?} {after:?}");
        }
    }

    #[test]
    fn it_is_not_guessed_which_of_two_signs_is_the_mark() {
        for (name, after, pasted) in [
            // One of two different marks goes: which is left?
            ("a\n\tb", "a\u{FFFD}b", false),
            // A sign pasted beside a mark, on either side of it.
            ("a\nb", "a\u{FFFD}\u{FFFD}b", true),
            // A sign pasted over a mark reads as no change at all.
            ("a\nb", "a\u{FFFD}b", true),
        ] {
            assert_eq!(typed(name, &[(after, pasted)]), None, "{name:?} {after:?}");
        }
        // Deleting the signs in question settles it.
        assert_eq!(
            typed("a\n\tb", &[("a\u{FFFD}b", false), ("ab", false)]).as_deref(),
            Some("ab")
        );
    }

    /// The few splits looked at answer as all of them would.
    #[test]
    fn every_split_is_heard() {
        let texts = |alphabet: &[char]| {
            let mut all = vec![String::new()];
            let mut longest = vec![String::new()];
            for _ in 0..4 {
                longest = longest
                    .iter()
                    .flat_map(|t| alphabet.iter().map(move |c| format!("{t}{c}")))
                    .collect();
                all.extend(longest.iter().cloned());
            }
            all
        };
        for name in texts(&['a', '\n', '\t']) {
            let (opened, before) = StandIns::open(&name);
            for after in texts(&['a', MARK]) {
                for pasted in [false, true] {
                    let mut stand_ins = opened.clone();
                    stand_ins.edit(&before, &after, pasted);
                    let expected = every_split(&opened, &before, &after, pasted);
                    assert_eq!(
                        stand_ins.sources, expected,
                        "{name:?} -> {after:?}, {pasted}"
                    );
                }
            }
        }
    }

    fn every_split(opened: &StandIns, before: &str, after: &str, pasted: bool) -> Vec<Source> {
        let old: Vec<char> = before.chars().collect();
        let new: Vec<char> = after.chars().collect();
        let same = |a: &[char], b: &[char]| a == b;
        let most = old.len().min(new.len().saturating_sub(usize::from(pasted)));
        let splits = |stayed: usize| {
            let old = &old;
            let new = &new;
            (0..=stayed).filter(move |head| {
                let tail = stayed - head;
                same(&old[..*head], &new[..*head])
                    && same(&old[old.len() - tail..], &new[new.len() - tail..])
            })
        };
        let stayed = (0..=most)
            .rev()
            .find(|stayed| splits(*stayed).next().is_some())
            .unwrap_or(0);
        (0..new.len())
            .map(|at| {
                splits(stayed)
                    .map(|head| {
                        if at < head {
                            opened.sources[at]
                        } else if at >= new.len() - (stayed - head) {
                            opened.sources[old.len() - (new.len() - at)]
                        } else {
                            Source::Plain
                        }
                    })
                    .reduce(|a, b| if a == b { a } else { Source::Unknown })
                    .unwrap_or(Source::Plain)
            })
            .collect()
    }
}
