//! File names made safe to read, in a row of the list as in a sentence.
//!
//! A name can hold any character but `/` and NUL, including ones that change
//! how the text *around* them is drawn: a newline breaks the sentence in
//! two, and a right-to-left override shows `cod.exe` as `exe.doc`. That
//! matters most where a person decides something by the name.
//!
//! Display only: never turn the result back into a path.

use std::ffi::OsStr;

use midgard::overflow;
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
/// and so are the three flags spelled with tag characters.
///
/// Some invisible characters are part of ordinary writing, and are only
/// marked where they can't be (see [`judge`]): a joiner or a variation
/// selector after a letter or a sign that takes none, a zero-width space
/// with no Thai, Lao, Khmer, Burmese or Tibetan letter beside it, and a
/// direction mark in a name without right-to-left letters or between two
/// Latin letters or digits. Where they belong, joiners and selectors are
/// kept, and the space and the direction marks are left out, which also
/// keeps a mark from moving the punctuation around the name.
///
/// Each name is judged by itself, never against the others in its folder:
/// two Hebrew names that differ only in a direction mark still look the same.
///
/// Three things are marked so that a name can't mislead: a space or another
/// blank character at either end; every character of a name in which nothing
/// at all would be seen, so it never reads empty; and combining marks past
/// [`MAX_MARKS`] on one letter, which would be drawn over the text around.
pub fn readable(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    // Nearly every name is printable ASCII with no space at either end, which
    // none of the rules below touches. This is for the rows of a listing,
    // whose names are looked at again for every frame.
    if is_plain(&name) {
        return name.into_owned();
    }
    let out = cleaned(&name);
    if !out.chars().any(is_visible) {
        return name.chars().map(|_| REPLACEMENT).collect();
    }
    mark_blank_ends(&limit_marks(&out))
}

/// Whether no rule of [`readable`] can change `name`.
fn is_plain(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| matches!(b, b' '..=b'~'))
        && !name.starts_with(' ')
        && !name.ends_with(' ')
}

/// [`readable`] for a whole sentence, such as a reason a server words. The
/// rules about a name's ends and a name with nothing to see don't apply: a
/// sentence may end in a space.
pub fn readable_words(text: &str) -> String {
    limit_marks(&cleaned(text))
}

/// `text` with the characters that change or hide what is around them marked
/// or left out.
fn cleaned(text: &str) -> String {
    judged(text)
        .filter_map(|(c, verdict)| match verdict {
            Verdict::Keep => Some(c),
            Verdict::Mark => Some(REPLACEMENT),
            Verdict::LeaveOut => None,
        })
        .collect()
}

/// What [`readable`] does with one character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Keep,
    LeaveOut,
    Mark,
}

/// Each character of `text` with what is done with it.
fn judged(text: &str) -> impl Iterator<Item = (char, Verdict)> {
    let mut chars = text.char_indices().peekable();
    // Looked for only when a direction mark is met.
    let mut right_to_left = None;
    let mut previous = None;
    // The characters of a tag flag still to be passed on.
    let mut flag_left = 0;
    std::iter::from_fn(move || {
        let (at, c) = chars.next()?;
        if flag_left == 0 {
            let rest = text.get(at..).unwrap_or_default();
            if let Some(flag) = TAG_FLAGS.iter().find(|flag| starts_with(rest, *flag)) {
                flag_left = flag.len();
            }
        }
        let verdict = if flag_left > 0 {
            flag_left -= 1;
            Verdict::Keep
        } else {
            let right_to_left = is_direction_mark(c)
                && *right_to_left.get_or_insert_with(|| text.chars().any(is_right_to_left));
            let next = chars.peek().map(|(_, c)| *c);
            judge(previous, c, next, right_to_left)
        };
        previous = Some(c);
        Some((c, verdict))
    })
}

/// The characters of `text` that [`readable`] marks one by one, each with
/// `true`, among all the others. For a field that has to show them too.
pub fn marked(text: &str) -> impl Iterator<Item = (char, bool)> {
    judged(text).map(|(c, verdict)| (c, verdict == Verdict::Mark))
}

/// The one rule for what is done with `c`, between `previous` and `next`.
/// `right_to_left` says whether the whole text has a right-to-left letter; it
/// is read for direction marks only.
fn judge(previous: Option<char>, c: char, next: Option<char>, right_to_left: bool) -> Verdict {
    let after = |test: fn(char) -> bool| previous.is_some_and(test);
    let kept = |belongs: bool| {
        if belongs {
            Verdict::Keep
        } else {
            Verdict::Mark
        }
    };
    match c {
        _ if is_direction_mark(c) => {
            // Between two Latin letters or digits a mark turns nothing round,
            // and a second mark in a row adds nothing.
            let latin = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
            if right_to_left && !(latin(previous) && latin(next)) && !after(is_direction_mark) {
                Verdict::LeaveOut
            } else {
                Verdict::Mark
            }
        }
        // The zero-width space: where words are not set apart by spaces.
        '\u{200B}' => {
            if after(takes_break) || next.is_some_and(takes_break) {
                Verdict::LeaveOut
            } else {
                Verdict::Mark
            }
        }
        // The joiners.
        '\u{200C}' | '\u{200D}' => kept(after(takes_joiner)),
        // Variation selectors.
        '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' => {
            // A keycap: "1", the selector, the key around it.
            let keycap =
                next == Some('\u{20E3}') && after(|c| c.is_ascii_digit() || matches!(c, '#' | '*'));
            kept(keycap || after(takes_selector))
        }
        // Mongolian selectors and vowel separator.
        '\u{180B}'..='\u{180F}' => kept(after(|c| matches!(c, '\u{1800}'..='\u{18AF}'))),
        // The grapheme joiner, between combining marks.
        '\u{034F}' => kept(after(|c| is_visible(c) && is_zero_width(c))),
        // Khmer inherent vowels.
        '\u{17B4}' | '\u{17B5}' => kept(after(|c| matches!(c, '\u{1780}'..='\u{17FF}'))),
        // Shorthand and musical controls.
        '\u{1BCA0}'..='\u{1BCA3}' => kept(after(|c| matches!(c, '\u{1BC00}'..='\u{1BCA3}'))),
        '\u{1D173}'..='\u{1D17A}' => kept(after(|c| matches!(c, '\u{1D100}'..='\u{1D1FF}'))),
        _ => kept(!is_disruptive(c)),
    }
}

/// The left-to-right, right-to-left and Arabic letter marks.
fn is_direction_mark(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}')
}

/// A letter written from right to left.
fn is_right_to_left(c: char) -> bool {
    c.is_alphabetic()
        && matches!(c,
            '\u{0590}'..='\u{08FF}' | '\u{FB1D}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFC}'
            | '\u{10800}'..='\u{10FFF}' | '\u{1E800}'..='\u{1EFFF}')
}

/// A letter of Thai, Lao, Tibetan, Burmese or Khmer.
fn takes_break(c: char) -> bool {
    matches!(c,
        '\u{0E00}'..='\u{0FFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}'
        | '\u{1980}'..='\u{19DF}' | '\u{1A20}'..='\u{1AAF}' | '\u{AA60}'..='\u{AA7F}')
}

/// What a joiner may follow: the letters of the scripts that join (Arabic
/// and its neighbours, the Indic and South-East Asian ones, Mongolian) and
/// emoji with their selector.
fn takes_joiner(c: char) -> bool {
    matches!(c,
        '\u{0600}'..='\u{08FF}' | '\u{0900}'..='\u{0DFF}' | '\u{0F00}'..='\u{109F}'
        | '\u{1780}'..='\u{18AF}' | '\u{1900}'..='\u{1CFF}' | '\u{2600}'..='\u{27BF}'
        | '\u{2B00}'..='\u{2BFF}' | '\u{A800}'..='\u{ABFF}' | '\u{FB50}'..='\u{FDFF}'
        | '\u{FE0F}' | '\u{FE70}'..='\u{FEFC}' | '\u{10A00}'..='\u{11FFF}'
        | '\u{1F000}'..='\u{1FAFF}')
}

/// What has other looks for a variation selector to choose between: signs
/// and emoji, ideographs, Burmese, Mongolian and Phags-pa letters.
fn takes_selector(c: char) -> bool {
    matches!(c,
        '\u{00A9}' | '\u{00AE}' | '\u{203C}' | '\u{2049}' | '\u{2100}'..='\u{2BFF}'
        | '\u{3000}'..='\u{33FF}' | '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{1000}'..='\u{109F}' | '\u{1800}'..='\u{18AF}' | '\u{A840}'..='\u{A87F}'
        | '\u{1F000}'..='\u{1FAFF}' | '\u{20000}'..='\u{3FFFF}')
}

/// How many characters that take no room of their own may follow one another.
/// Real writing stays within this: Vietnamese, Thai, Arabic, Hebrew with its
/// accents and Tibetan stacks use five or fewer on a letter.
const MAX_MARKS: usize = 5;

/// Combining marks and other characters that don't move the pen.
fn is_zero_width(c: char) -> bool {
    // `truncate` leaves alone what fits in no room at all.
    let mut buffer = [0; 4];
    !overflow::truncate(c.encode_utf8(&mut buffer), 0).is_empty()
}

/// Keeps the first [`MAX_MARKS`] of a run of marks and puts one U+FFFD in
/// place of all the others.
fn limit_marks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for c in text.chars() {
        // The tags of a flag are a spelling, not marks that stack up.
        if !is_zero_width(c) || matches!(c, '\u{E0000}'..='\u{E007F}') {
            run = 0;
        } else {
            run += 1;
        }
        if run <= MAX_MARKS {
            out.push(c);
        } else if run == MAX_MARKS + 1 {
            out.push(REPLACEMENT);
        }
    }
    out
}

/// Drawn as empty room.
fn is_blank(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            // Hangul fillers and the empty braille pattern.
            '\u{115F}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{FFA0}'
        )
}

/// Whether anything is seen where `c` is: not blank, and not one of the
/// characters that are drawn as nothing or only change another one.
fn is_visible(c: char) -> bool {
    !is_blank(c)
        && !matches!(
            c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{17B4}' | '\u{17B5}'
                | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
                | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// A blank at the start or the end of a name is easy to miss inside the
/// question's quotes, so it is marked.
fn mark_blank_ends(text: &str) -> String {
    let start = text.len() - text.trim_start_matches(is_blank).len();
    let end = text.trim_end_matches(is_blank).len().max(start);
    text.char_indices()
        .map(|(at, c)| {
            if at < start || at >= end {
                REPLACEMENT
            } else {
                c
            }
        })
        .collect()
}

fn starts_with(text: &str, prefix: &[char]) -> bool {
    let mut chars = text.chars();
    prefix.iter().all(|c| chars.next() == Some(*c))
}

/// What is marked wherever it is.
fn is_disruptive(c: char) -> bool {
    c.is_control()
        || matches!(c,
            // The embeddings, overrides and isolates that set direction.
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            // Line and paragraph separators.
            | '\u{2028}' | '\u{2029}'
            // Drawn as nothing: soft hyphen, word joiner and its kin, byte
            // order mark, annotation controls, tags and the rest of their
            // block.
            | '\u{00AD}' | '\u{2060}'..='\u{2065}'
            | '\u{206A}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF0}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E00FF}' | '\u{E01F0}'..='\u{E0FFF}')
}

/// How many graphemes from the end of a name [`shorten_until`] looks in for
/// the dot that starts its extension, `.tar.gz` and `.pdf.exe` included.
const EXTENSION_REACH: usize = 12;

/// Cuts graphemes from the middle of `name`, the fewest that make `fits`
/// true, and puts "…" where they were. The end of the name keeps half of what
/// is left, and never less than its extension. `None` if not even "…" with
/// the extension (or two graphemes of a name without one) fits.
///
/// Unlike [`elide_middle`], which counts width units, this is for a caller
/// that can measure the text.
pub fn shorten_until(name: &str, fits: impl Fn(&str) -> bool) -> Option<String> {
    if fits(name) {
        return Some(name.to_owned());
    }
    let graphemes: Vec<&str> = name.graphemes(true).collect();
    let count = graphemes.len();
    // The extension, from the first dot near the end. A dot that begins the
    // name is not one.
    let reach = count.saturating_sub(EXTENSION_REACH).max(1);
    let extension = graphemes
        .iter()
        .skip(reach)
        .position(|g| *g == ".")
        .map_or(0, |at| count - reach - at);
    let cut_to = |kept: usize| {
        let tail = (kept / 2).max(extension.min(kept));
        let head: String = graphemes.iter().take(kept - tail).copied().collect();
        let tail: String = graphemes.iter().skip(count - tail).copied().collect();
        format!("{head}…{tail}")
    };
    // The most graphemes that can be kept, found by halving: more of them is
    // never narrower.
    let mut low = extension.max(2);
    let mut high = count.checked_sub(1)?;
    let mut best = None;
    while low <= high {
        let kept = low + (high - low) / 2;
        let cut = cut_to(kept);
        if fits(&cut) {
            best = Some(cut);
            low = kept + 1;
        } else {
            high = kept.checked_sub(1)?;
        }
    }
    best
}

/// [`overflow::truncate`], which cuts from the end, but never inside a
/// grapheme: what would be split goes whole.
pub fn elide_end(text: &str, max_units: usize) -> String {
    let cut = overflow::truncate(text, max_units);
    if cut == text {
        return cut;
    }
    // The characters `truncate` kept, without its "…".
    let kept = cut.chars().count().saturating_sub(1);
    let mut used = 0;
    let head: String = text
        .graphemes(true)
        .take_while(|g| {
            used += g.chars().count();
            used <= kept
        })
        .collect();
    format!("{head}…")
}

/// Shortens `text` to at most `max_units` width units (see
/// `midgard::overflow`), cutting from the middle, so both the start of a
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
    fn a_sentence_keeps_its_blank_ends_and_loses_what_could_mislead() {
        assert_eq!(readable_words("gone "), "gone ");
        assert_eq!(readable_words(""), "");
        assert_eq!(
            readable_words("a\nb\u{202E}c\u{200F}"),
            "a\u{FFFD}b\u{FFFD}c\u{FFFD}"
        );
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
    fn an_invisible_character_that_does_not_belong_is_marked() {
        for c in [
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{061C}',
            '\u{FE0F}',
            '\u{FE00}',
            '\u{E0100}',
            '\u{180E}',
            '\u{034F}',
            '\u{17B4}',
            '\u{1D173}',
            '\u{FFF9}',
            '\u{E01F0}',
        ] {
            let name = format!("in{c}voice.pdf");
            assert_eq!(read(&name), "in\u{FFFD}voice.pdf", "{c:?}");
        }
        assert_eq!(read("invoice.pdf\u{200F}"), "invoice.pdf\u{FFFD}");
        // Nothing but invisible characters must not read as no name at all.
        assert_eq!(read("\u{200B}\u{200F}"), "\u{FFFD}\u{FFFD}");
        // Another script elsewhere in the name excuses nothing here.
        assert_eq!(read("in\u{200B}voice ไทย"), "in\u{FFFD}voice ไทย");
        assert_eq!(read("in\u{200F}voice דוח"), "in\u{FFFD}voice דוח");
        assert_eq!(
            read("דוח\u{200F}\u{200F}.pdf"),
            "דוח\u{FFFD}.pdf",
            "a second mark adds nothing"
        );
    }

    #[test]
    fn right_to_left_names_with_direction_marks_read_as_before() {
        for c in ['\u{200E}', '\u{200F}', '\u{061C}'] {
            for (name, shown) in [
                (format!("דוח{c}.pdf"), "דוח.pdf"),
                (format!("تقرير {c}2026{c}.pdf"), "تقرير 2026.pdf"),
                (format!("{c}דוח abc{c} (1).txt"), "דוח abc (1).txt"),
            ] {
                assert_eq!(read(&name), shown, "{c:?}");
            }
        }
    }

    #[test]
    fn invisible_characters_of_ordinary_writing_stay_unmarked() {
        // A zero-width space between words that no space sets apart.
        for name in [
            "ภาษา\u{200B}ไทย",
            "ខ្មែរ\u{200B}ខ្មែរ",
            "မြန်\u{200B}မာ",
            "PDF\u{200B}ไทย",
        ] {
            assert_eq!(read(name), name.replace('\u{200B}', ""), "{name:?}");
        }
        for name in [
            // Persian, Devanagari, Sinhala, Malayalam.
            "می\u{200C}خواهم",
            "क\u{94D}\u{200D}ष",
            "ක\u{DCA}\u{200D}ර",
            "ന\u{D4D}\u{200D}",
            // Emoji.
            "👨\u{200D}👩\u{200D}👧",
            "🏳\u{FE0F}\u{200D}🌈",
            "🏃🏽\u{200D}♀\u{FE0F}",
            "❤\u{FE0F}",
            "©\u{FE0F}",
            "1\u{FE0F}\u{20E3}",
            "葛\u{E0100}",
            "ᠠ\u{180B}",
            "a\u{301}\u{34F}\u{323}",
        ] {
            assert_eq!(read(name), name);
        }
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
    fn a_name_with_nothing_to_see_is_marked_in_every_character() {
        for name in [
            "\u{200C}\u{200D}\u{200B}",
            "\u{FE0F}\u{034F}",
            "\u{3164}",
            "\u{2800}\u{2800}",
            "   ",
            "\u{200B}\u{200F}",
            "\u{180B}\u{115F}",
        ] {
            let marks = "\u{FFFD}".repeat(name.chars().count());
            assert_eq!(read(name), marks, "{name:?}");
        }
    }

    #[test]
    fn a_blank_at_either_end_is_marked() {
        assert_eq!(read("  a b.txt "), "\u{FFFD}\u{FFFD}a b.txt\u{FFFD}");
        assert_eq!(read("a.txt\u{3164}"), "a.txt\u{FFFD}");
        // A blank before something that is left out is at the end too.
        assert_eq!(read("ד.txt \u{200F}"), "ד.txt\u{FFFD}");
        // What only changes the letter before it is not a blank.
        assert_eq!(read("\u{2764}\u{FE0F}"), "\u{2764}\u{FE0F}");
    }

    #[test]
    fn marks_piled_on_one_letter_are_limited() {
        let piled = format!("a{}b{}", "\u{301}".repeat(120), "\u{316}".repeat(6));
        let kept = |mark: &str| format!("{}\u{FFFD}", mark.repeat(MAX_MARKS));
        assert_eq!(
            read(&piled),
            format!("a{}b{}", kept("\u{301}"), kept("\u{316}"))
        );
        // Real stacks: Vietnamese written apart, pointed and accented Hebrew,
        // a Tibetan stack, and the next letter starts over.
        for name in [
            "e\u{323}\u{302}e\u{323}\u{302}",
            "ש\u{5C1}\u{5BC}\u{5B8}\u{5BD}\u{591}",
            "\u{F66}\u{F92}\u{FB2}\u{F74}\u{F7E}",
        ] {
            assert_eq!(read(name), name);
        }
    }

    /// Ten narrow characters fit.
    fn ten(text: &str) -> bool {
        text.chars().count() <= 10
    }

    #[test]
    fn measured_shortening_keeps_the_extension() {
        let cut = |name: &str| shorten_until(name, ten);
        assert_eq!(cut("short.txt").as_deref(), Some("short.txt"));
        assert_eq!(cut("abcdefghijklmnop").as_deref(), Some("abcde…mnop"));
        assert_eq!(cut("abcdefghij.pdf.exe").as_deref(), Some("a….pdf.exe"));
        assert_eq!(cut(".bashrc-and-more").as_deref(), Some(".bash…more"));
        // Only the head can give way.
        let narrow = |text: &str| text.chars().count() <= 5;
        assert_eq!(
            shorten_until("abcdefgh.exe", narrow).as_deref(),
            Some("….exe")
        );
        assert_eq!(shorten_until("abcdefgh.exe", |t| t.len() < 4), None);
        assert_eq!(shorten_until("a", |_| false), None);
    }

    /// The quick way out takes no name that the full rules would change.
    #[test]
    fn the_quick_way_out_agrees_with_the_full_rules() {
        let full = |name: &str| mark_blank_ends(&limit_marks(&cleaned(name)));
        for c in (0..=0x7f_u8).map(char::from) {
            for name in [
                format!("{c}"),
                format!("{c}a"),
                format!("a{c}"),
                format!("a{c}a"),
            ] {
                if is_plain(&name) {
                    assert_eq!(full(&name), name, "{name:?}");
                    assert!(name.chars().any(is_visible), "{name:?}");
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
