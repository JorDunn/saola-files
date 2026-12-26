//! File names made safe to read inside a sentence.
//!
//! A name can hold any character but `/` and NUL, including ones that change
//! how the text *around* them is drawn: a newline breaks the sentence in
//! two, and a right-to-left override shows `cod.exe` as `exe.doc`. That
//! matters most where a person decides something by the name.
//!
//! Display only: never turn the result back into a path.

use std::ffi::OsStr;

use saola_theme::overflow;

/// Stands in for each character replaced by [`readable`]: visible, so a
/// strange name looks strange instead of looking like another one. It is
/// also what `to_string_lossy` puts where a name isn't valid UTF-8.
const REPLACEMENT: char = '\u{FFFD}';

/// `name` with every control, text-direction and invisible character
/// replaced by U+FFFD. Ordinary right-to-left letters are kept, and so are
/// the zero-width joiners that emoji and several scripts need.
pub fn readable(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .map(|c| if is_disruptive(c) { REPLACEMENT } else { c })
        .collect()
}

fn is_disruptive(c: char) -> bool {
    c.is_control()
        || matches!(c,
            // Marks, embeddings, overrides and isolates that set direction.
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            // Line and paragraph separators.
            | '\u{2028}' | '\u{2029}'
            // Drawn as nothing: soft hyphen, zero-width space, word joiner
            // and its kin, byte order mark, tags.
            | '\u{00AD}' | '\u{200B}' | '\u{2060}'..='\u{2065}'
            | '\u{206A}'..='\u{206F}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}')
}

/// Shortens `text` to at most `max_units` width units (see
/// `saola_theme::overflow`), cutting from the middle, so both the start of a
/// name and its extension can still be read.
pub fn elide_middle(text: &str, max_units: usize) -> String {
    if overflow::truncate(text, max_units) == text {
        return text.to_owned();
    }
    // The head keeps the one ellipsis; the tail is the same cut made on the
    // reversed text, so its own ellipsis is paid for and then dropped.
    let head_units = max_units.div_ceil(2);
    let head = overflow::truncate(text, head_units);
    let reversed: String = text.chars().rev().collect();
    let tail = overflow::truncate(&reversed, max_units - head_units + 1);
    let tail: String = tail.chars().rev().skip(1).collect();
    format!("{head}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(name: &str) -> String {
        readable(OsStr::new(name))
    }

    #[test]
    fn characters_that_disturb_the_sentence_become_visible() {
        assert_eq!(read("cod\u{202E}exe.txt"), "cod\u{FFFD}exe.txt");
        assert_eq!(read("a\nb\tc\u{7f}"), "a\u{FFFD}b\u{FFFD}c\u{FFFD}");
        for c in [
            '\u{061C}',
            '\u{200E}',
            '\u{200F}',
            '\u{202A}',
            '\u{2066}',
            '\u{2069}',
            '\u{2028}',
            '\u{2029}',
            '\u{00AD}',
            '\u{200B}',
            '\u{2060}',
            '\u{FEFF}',
            '\u{E0041}',
        ] {
            assert_eq!(read(&format!("a{c}b")), "a\u{FFFD}b", "{c:?}");
        }
    }

    #[test]
    fn ordinary_names_in_any_script_are_untouched() {
        for name in [
            "a b.txt",
            "שלום.txt",
            "می\u{200C}خواهم",
            "👩\u{200D}💻.png",
            "設定",
        ] {
            assert_eq!(read(name), name);
        }
    }

    #[test]
    fn a_name_that_is_not_utf8_still_reads() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(readable(OsStr::from_bytes(b"a\xffb")), "a\u{FFFD}b");
    }

    #[test]
    fn the_middle_goes_and_both_ends_stay() {
        assert_eq!(elide_middle("short.txt", 9), "short.txt");
        assert_eq!(elide_middle("abcdefghij.txt", 9), "abcd….txt");
        // Wide characters cost two; the result never exceeds the budget.
        assert_eq!(elide_middle("設定設定設定.txt", 9), "設定….txt");
        for units in 0..4 {
            assert!(elide_middle("abcdefghij", units).chars().count() <= units);
        }
    }
}
