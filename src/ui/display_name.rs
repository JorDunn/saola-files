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
use unicode_segmentation::UnicodeSegmentation;

/// Stands in for each character replaced by [`readable`]: visible, so a
/// strange name looks strange instead of looking like another one. It is
/// also what `to_string_lossy` puts where a name isn't valid UTF-8.
const REPLACEMENT: char = '\u{FFFD}';

/// The flags spelled with tag characters: the black flag, the region's
/// letters as tags, and the tag that ends them (England, Scotland, Wales).
/// Any other tag sequence draws as a plain black flag or as nothing, so it
/// could hide text in a name, and is marked like a lone tag.
const TAG_FLAGS: [[char; 7]; 3] = [
    tag_flag(['\u{E0065}', '\u{E006E}', '\u{E0067}']), // gb eng
    tag_flag(['\u{E0073}', '\u{E0063}', '\u{E0074}']), // gb sct
    tag_flag(['\u{E0077}', '\u{E006C}', '\u{E0073}']), // gb wls
];

/// The black flag, the tags for "gb", the three for the part of it, and the
/// end tag.
const fn tag_flag([a, b, c]: [char; 3]) -> [char; 7] {
    ['\u{1F3F4}', '\u{E0067}', '\u{E0062}', a, b, c, '\u{E007F}']
}

/// `name` with every control, text-direction override and invisible
/// character replaced by U+FFFD. Ordinary right-to-left letters are kept,
/// and so are the zero-width joiners that emoji and several scripts need and
/// the three flags spelled with tag characters.
///
/// The zero-width space and the two direction marks are left out without a
/// mark: Khmer, Thai, Burmese, Arabic and Hebrew names use them ordinarily.
/// A name of nothing but those is marked after all, so it never reads empty.
pub fn readable(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    let mut rest: &str = &name;
    let mut out = String::with_capacity(rest.len());
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        if let Some(flag) = TAG_FLAGS.iter().find(|flag| starts_with(rest, *flag)) {
            out.extend(flag);
            taken = flag.iter().map(|c| c.len_utf8()).sum();
        } else if !is_dropped(c) {
            out.push(if is_disruptive(c) { REPLACEMENT } else { c });
        }
        rest = rest.get(taken..).unwrap_or_default();
    }
    if out.is_empty() {
        return name.chars().map(|_| REPLACEMENT).collect();
    }
    out
}

fn starts_with(text: &str, prefix: &[char]) -> bool {
    let mut chars = text.chars();
    prefix.iter().all(|c| chars.next() == Some(*c))
}

/// The zero-width space and the left-to-right and right-to-left marks. They
/// draw nothing, and leaving them out also keeps a mark from moving the
/// punctuation around the name.
fn is_dropped(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{200E}' | '\u{200F}')
}

fn is_disruptive(c: char) -> bool {
    c.is_control()
        || matches!(c,
            // The Arabic letter mark, and the embeddings, overrides and
            // isolates that set direction.
            '\u{061C}' | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            // Line and paragraph separators.
            | '\u{2028}' | '\u{2029}'
            // Drawn as nothing: soft hyphen, word joiner and its kin, byte
            // order mark, tags.
            | '\u{00AD}' | '\u{2060}'..='\u{2065}'
            | '\u{206A}'..='\u{206F}' | '\u{FEFF}' | '\u{E0000}'..='\u{E007F}')
}

/// Shortens `text` to at most `max_units` width units (see
/// `saola_theme::overflow`), cutting from the middle, so both the start of a
/// name and its extension can still be read. The cuts fall between graphemes
/// (what a reader sees as one character), so an accent stays on its letter
/// and a joined emoji stays whole.
pub fn elide_middle(text: &str, max_units: usize) -> String {
    if overflow::truncate(text, max_units) == text {
        return text.to_owned();
    }
    if max_units == 0 {
        return String::new();
    }
    // `truncate` says how many characters fit at each end: the head keeps
    // the one ellipsis; the tail is the same cut made on the reversed text,
    // so its own ellipsis is paid for and then not counted.
    let head_units = max_units.div_ceil(2);
    let head_chars = overflow::truncate(text, head_units)
        .chars()
        .count()
        .saturating_sub(1);
    let reversed: String = text.chars().rev().collect();
    let tail_chars = overflow::truncate(&reversed, max_units - head_units + 1)
        .chars()
        .count()
        .saturating_sub(1);

    // Then each end takes only the whole graphemes within those characters.
    let mut used = 0;
    let head: String = text
        .graphemes(true)
        .take_while(|g| {
            used += g.chars().count();
            used <= head_chars
        })
        .collect();
    let mut used = 0;
    let mut tail: Vec<&str> = text
        .graphemes(true)
        .rev()
        .take_while(|g| {
            used += g.chars().count();
            used <= tail_chars
        })
        .collect();
    tail.reverse();
    format!("{head}…{}", tail.concat())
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
            '\u{202A}',
            '\u{2066}',
            '\u{2069}',
            '\u{2028}',
            '\u{2029}',
            '\u{00AD}',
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

    fn england() -> String {
        TAG_FLAGS[0].iter().collect()
    }

    #[test]
    fn the_flags_spelled_with_tags_are_untouched() {
        for flag in TAG_FLAGS {
            let flag: String = flag.iter().collect();
            let name = format!("{flag} {flag}.png");
            assert_eq!(read(&name), name);
        }
    }

    #[test]
    fn tags_outside_a_known_flag_are_marked() {
        // No black flag before them, no end tag, another "region".
        let england = england();
        let headless: String = england.chars().skip(1).collect();
        assert!(!read(&headless).contains('\u{E007F}'));
        let unended: String = england.chars().take(6).collect();
        assert_eq!(read(&unended), format!("\u{1F3F4}{}", "\u{FFFD}".repeat(5)));
        assert_eq!(
            read("\u{1F3F4}\u{E0068}\u{E0069}\u{E007F}"),
            format!("\u{1F3F4}{}", "\u{FFFD}".repeat(3))
        );
        assert_eq!(
            read(&format!("{england}\u{E0041}")),
            format!("{england}\u{FFFD}")
        );
    }

    #[test]
    fn the_zero_width_space_and_direction_marks_are_dropped() {
        for c in ['\u{200B}', '\u{200E}', '\u{200F}'] {
            assert_eq!(read(&format!("a{c}b")), "ab", "{c:?}");
        }
        // Nothing but dropped characters must not read as no name at all.
        assert_eq!(read("\u{200B}\u{200F}"), "\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn shortening_never_cuts_through_a_grapheme() {
        let family = "👩\u{200D}👩\u{200D}👧";
        let england = england();
        for piece in ["e\u{301}", family, &england, "🇸🇪", "क\u{94D}ष"] {
            let text = piece.repeat(12);
            for units in 1..40 {
                let cut = elide_middle(&text, units);
                // A wide enough budget keeps all of it.
                let Some((head, tail)) = cut.split_once('…') else {
                    assert_eq!(cut, text, "{units}");
                    continue;
                };
                for end in [head, tail] {
                    assert_eq!(end.len() % piece.len(), 0, "{units}: {cut:?}");
                    assert_eq!(end, piece.repeat(end.len() / piece.len()));
                }
            }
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
