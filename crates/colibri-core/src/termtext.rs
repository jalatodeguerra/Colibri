//! Text in a terminal: the columns it takes, its grapheme clusters, and the escape sequences in
//! it. The methods `str.display_width`, `graphemes`, `strip_ansi` and `truncate_width`.
//!
//! The width of a text is what its characters take in a terminal that follows Unicode's rules
//! (`unicode-width`: East Asian wide and fullwidth characters and most emoji are two columns,
//! combining marks, joiners and variation selectors none, an emoji ZWJ sequence or a flag is
//! two) with these differences: terminal escape sequences take no columns, and neither do the
//! other control characters (a tab or a newline has no width of its own: where it moves the
//! cursor depends on the terminal and what is already on the line). Characters whose width
//! Unicode calls ambiguous are one column, as outside East Asian contexts.
//!
//! An escape sequence is one of: CSI (`ESC [`, parameter bytes, intermediate bytes, a final
//! byte), OSC (`ESC ]` to BEL or `ESC \`), a string command (`ESC P`, `X`, `^`, `_` to `ESC \`),
//! or `ESC`, intermediate bytes and a final byte (`ESC 7`, `ESC ( B`). One that is cut short by
//! the end of the text takes what is there. The 8-bit forms (U+009B and the other C1 controls)
//! are control characters like any other.

use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// How many bytes the escape sequence that starts `bytes` (which starts with `ESC`) takes. A
/// lone `ESC`, one that no sequence starts, is one byte.
fn escape_len(bytes: &[u8]) -> usize {
    let at = |i: usize| bytes.get(i).copied();
    let skip = |mut i: usize, class: std::ops::RangeInclusive<u8>| {
        while at(i).is_some_and(|b| class.contains(&b)) {
            i += 1;
        }
        i
    };
    match at(1) {
        None => 1,
        // CSI: parameter bytes, intermediate bytes, one final byte.
        Some(b'[') => {
            let i = skip(skip(2, 0x30..=0x3f), 0x20..=0x2f);
            if at(i).is_some_and(|b| (0x40..=0x7e).contains(&b)) {
                i + 1
            } else {
                i
            }
        }
        // OSC ends at BEL or at the string terminator `ESC \`; the string commands only at the
        // latter.
        Some(kind @ (b']' | b'P' | b'X' | b'^' | b'_')) => {
            let mut i = 2;
            while let Some(b) = at(i) {
                if kind == b']' && b == BEL {
                    return i + 1;
                }
                if b == ESC && at(i + 1) == Some(b'\\') {
                    return i + 2;
                }
                i += 1;
            }
            i
        }
        // `ESC`, intermediates, a final byte.
        Some(_) => {
            let i = skip(1, 0x20..=0x2f);
            if at(i).is_some_and(|b| (0x30..=0x7e).contains(&b)) {
                i + 1
            } else {
                1
            }
        }
    }
}

/// The text up to the next escape sequence, and the sequence (empty at the end of the text).
fn next_piece(s: &str) -> (&str, &str, &str) {
    match s.find('\x1b') {
        None => (s, "", ""),
        Some(i) => {
            let n = escape_len(&s.as_bytes()[i..]);
            (&s[..i], &s[i..i + n], &s[i + n..])
        }
    }
}

/// The text with its escape sequences taken out; borrowed when it has none.
pub(crate) fn strip_ansi(s: &str) -> Cow<'_, str> {
    if !s.contains('\x1b') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        let (text, _sequence, after) = next_piece(rest);
        out.push_str(text);
        rest = after;
    }
    Cow::Owned(out)
}

/// The columns of a text that has no escape sequences.
fn text_width(text: &str) -> usize {
    if text.is_ascii() {
        return text.bytes().filter(|b| (0x20..0x7f).contains(b)).count();
    }
    let mut total = 0;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c.is_control() {
            total += text[start..i].width();
            start = i + c.len_utf8();
        }
    }
    total + text[start..].width()
}

/// The columns the text takes in a terminal.
pub(crate) fn display_width(s: &str) -> usize {
    let mut total = 0;
    let mut rest = s;
    while !rest.is_empty() {
        let (text, _sequence, after) = next_piece(rest);
        total += text_width(text);
        rest = after;
    }
    total
}

/// The extended grapheme clusters of the text (UAX #29), escape sequences not told apart.
pub(crate) fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    s.graphemes(true)
}

/// The text cut to at most `width` columns, never inside a grapheme cluster, and ending in
/// `ellipsis` when something was cut (the ellipsis counts in the width; one that is wider than
/// `width` itself is left out). Escape sequences are kept whole: those before the cut stay where
/// they are, and those after it follow the ellipsis, so a colour that was set is also reset.
pub(crate) fn truncate_width(s: &str, width: usize, ellipsis: &str) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    let ellipsis_width = display_width(ellipsis);
    let (budget, ellipsis) = if ellipsis_width <= width {
        (width - ellipsis_width, ellipsis)
    } else {
        (width, "")
    };
    let mut out = String::with_capacity(s.len().min(width.saturating_mul(4)) + ellipsis.len());
    let mut after_cut = String::new();
    let mut used = 0;
    let mut cut = false;
    let mut rest = s;
    while !rest.is_empty() {
        let (text, sequence, after) = next_piece(rest);
        if !cut {
            for g in graphemes(text) {
                let w = text_width(g);
                if used + w > budget {
                    cut = true;
                    break;
                }
                used += w;
                out.push_str(g);
            }
        }
        if cut {
            after_cut.push_str(sequence);
        } else {
            out.push_str(sequence);
        }
        rest = after;
    }
    out.push_str(ellipsis);
    out.push_str(&after_cut);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_one_column_a_character() {
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width("a b"), 3);
    }

    #[test]
    fn wide_characters_are_two_columns_and_combining_marks_none() {
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(display_width("ｈｅｌｌｏ"), 10);
        // "e" and a combining acute accent.
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("한국어"), 6);
    }

    #[test]
    fn emoji_clusters_are_two_columns_each() {
        assert_eq!(display_width("😀"), 2);
        // A ZWJ sequence (woman, ZWJ, scientist) and a skin tone modifier.
        assert_eq!(display_width("👩\u{200d}🔬"), 2);
        assert_eq!(display_width("👍🏽"), 2);
        // A flag is two regional indicators.
        assert_eq!(display_width("🇺🇸"), 2);
        // A text-style symbol with the emoji selector.
        assert_eq!(display_width("❤\u{fe0f}"), 2);
        assert_eq!(graphemes("👩\u{200d}🔬👍🏽🇺🇸").count(), 3);
    }

    #[test]
    fn zero_width_characters_and_other_controls_take_no_columns() {
        assert_eq!(display_width("a\u{200b}b"), 2);
        assert_eq!(display_width("a\tb\nc\r\nd"), 4);
        assert_eq!(display_width("\u{7}\u{0}\u{7f}\u{85}"), 0);
    }

    #[test]
    fn escape_sequences_take_no_columns() {
        assert_eq!(display_width("\x1b[31mred\x1b[0m"), 3);
        assert_eq!(display_width("\x1b[1;38;5;208mbold\x1b[m"), 4);
        // OSC 8 hyperlinks, ended by BEL and by ST.
        assert_eq!(
            display_width("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            4
        );
        assert_eq!(
            display_width("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            4
        );
        // Cursor movement and a two-byte sequence.
        assert_eq!(display_width("\x1b[2K\x1b[10Ahi\x1b7\x1bc"), 2);
        // A sequence with an intermediate byte, a string command, and a lone ESC.
        assert_eq!(display_width("\x1b(Bx\x1bP1$r\x1b\\y\x1b"), 2);
        // Wide text inside colours.
        assert_eq!(display_width("\x1b[32m日本\x1b[0m"), 4);
    }

    #[test]
    fn a_sequence_cut_short_takes_what_is_there() {
        assert_eq!(display_width("ab\x1b[31"), 2);
        assert_eq!(display_width("ab\x1b]0;title"), 2);
        assert_eq!(display_width("ab\x1b"), 2);
        // A CSI cut by a character that cannot be part of it: the rest is text.
        assert_eq!(display_width("\x1b[31\u{e9}x"), 2);
    }

    #[test]
    fn strip_ansi_keeps_the_text() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert!(matches!(strip_ansi("plain"), Cow::Borrowed(_)));
        assert_eq!(
            strip_ansi("\x1b[31mred\x1b[0m and \x1b[1mbold\x1b[0m"),
            "red and bold"
        );
        assert_eq!(strip_ansi("\x1b]8;;u\x07日本\x1b]8;;\x07"), "日本");
        assert_eq!(strip_ansi("a\x1bb"), "a");
        assert_eq!(strip_ansi("tab\there"), "tab\there");
    }

    #[test]
    fn graphemes_are_clusters_not_characters() {
        let g: Vec<&str> = graphemes("e\u{301}a👩\u{200d}🔬\r\n").collect();
        assert_eq!(g, ["e\u{301}", "a", "👩\u{200d}🔬", "\r\n"]);
        assert_eq!(graphemes("").count(), 0);
    }

    #[test]
    fn a_text_that_fits_is_not_touched() {
        assert_eq!(truncate_width("hello", 5, "…"), "hello");
        assert_eq!(truncate_width("hello", 9, "…"), "hello");
        assert_eq!(truncate_width("", 0, "…"), "");
    }

    #[test]
    fn a_cut_text_ends_in_the_ellipsis_within_the_width() {
        assert_eq!(truncate_width("hello world", 8, "…"), "hello w…");
        assert_eq!(truncate_width("hello world", 8, "..."), "hello...");
        assert_eq!(truncate_width("hello world", 1, "…"), "…");
        assert_eq!(truncate_width("hello world", 0, "…"), "");
        for w in 0..14 {
            let cut = truncate_width("hello world", w, "…");
            assert!(display_width(&cut) <= w, "{w}: {cut:?}");
        }
    }

    #[test]
    fn a_grapheme_is_never_split_and_a_wide_one_that_does_not_fit_goes() {
        // Two wide characters take 4 columns; the third does not fit beside the ellipsis.
        assert_eq!(truncate_width("日本語です", 5, "…"), "日本…");
        assert_eq!(truncate_width("日本語です", 4, "…"), "日…");
        // Four columns of text and the ellipsis make five: the next character would make seven.
        assert_eq!(truncate_width("日本語です", 6, "…"), "日本…");
        assert_eq!(truncate_width("日本語です", 7, "…"), "日本語…");
        // An emoji sequence is one cluster.
        assert_eq!(truncate_width("ab👩\u{200d}🔬cd", 4, "…"), "ab…");
        assert_eq!(
            truncate_width("ab👩\u{200d}🔬cd", 5, "…"),
            "ab👩\u{200d}🔬…"
        );
        // A base with its combining mark stays together.
        assert_eq!(
            truncate_width("e\u{301}e\u{301}e\u{301}", 2, "…"),
            "e\u{301}…"
        );
    }

    #[test]
    fn an_ellipsis_wider_than_the_width_is_left_out() {
        assert_eq!(truncate_width("hello world", 2, "..."), "he");
        assert_eq!(truncate_width("hello world", 3, "..."), "...");
        assert_eq!(truncate_width("日本語", 3, "日本"), "日");
    }

    #[test]
    fn escape_sequences_stay_whole_and_the_ones_after_the_cut_follow_the_ellipsis() {
        assert_eq!(
            truncate_width("\x1b[31mhello world\x1b[0m", 8, "…"),
            "\x1b[31mhello w…\x1b[0m"
        );
        // Nothing is cut: the sequences stay.
        assert_eq!(
            truncate_width("\x1b[31mhi\x1b[0m", 5, "…"),
            "\x1b[31mhi\x1b[0m"
        );
        // A sequence between the kept text and the cut stays before the ellipsis.
        assert_eq!(
            truncate_width("\x1b[1mab\x1b[0mcdef", 3, "…"),
            "\x1b[1mab\x1b[0m…"
        );
        // Several after the cut, in order, and a hyperlink is not split.
        assert_eq!(
            truncate_width("\x1b[1mabcdef\x1b[0m\x1b]8;;u\x07", 4, "…"),
            "\x1b[1mabc…\x1b[0m\x1b]8;;u\x07"
        );
        let cut = truncate_width("\x1b]8;;http://x\x07日本語の文章\x1b]8;;\x07", 7, "…");
        assert_eq!(cut, "\x1b]8;;http://x\x07日本語…\x1b]8;;\x07");
        assert_eq!(display_width(&cut), 7);
    }
}
