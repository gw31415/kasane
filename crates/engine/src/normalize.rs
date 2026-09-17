use std::ops::Range;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

use crate::model::Normalization;

/// A character in the normalized search representation.
///
/// `source` always covers a complete extended grapheme cluster in `original`.
/// This lets callers use normalized character positions for matching while
/// still producing display ranges in the original UTF-8 string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedChar {
    pub(crate) ch: char,
    pub(crate) source: Range<usize>,
    pub(crate) boundary: Boundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boundary {
    None,
    Word,
    Uppercase,
}

/// Search representation of one original string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedText {
    pub(crate) original: String,
    pub(crate) chars: Vec<PreparedChar>,
    pub(crate) ascii_mask: u128,
}

/// Prepare an owned string for matching and retain source positions for every
/// normalized character.
pub(crate) fn prepare(original: String, config: Normalization) -> PreparedText {
    let mut chars = Vec::with_capacity(original.chars().count());
    let mut ascii_mask = 0u128;
    let mut previous_cluster = None;
    let mut clusters = original.grapheme_indices(true).peekable();

    while let Some((start, cluster)) = clusters.next() {
        let end = start + cluster.len();
        let next_cluster = clusters.peek().map(|(_, cluster)| *cluster);
        let boundary = boundary_kind(previous_cluster, cluster, next_cluster);
        let mut first = true;

        append_normalized_cluster(cluster, config, |ch| {
            if ch.is_ascii() {
                ascii_mask |= 1u128 << (ch as u32);
            }
            chars.push(PreparedChar {
                ch,
                source: start..end,
                // A boundary is before the source grapheme, not before every
                // character produced by compatibility/case normalization.
                boundary: if std::mem::replace(&mut first, false) {
                    boundary
                } else {
                    Boundary::None
                },
            });
        });

        previous_cluster = Some(cluster);
    }

    PreparedText {
        original,
        chars,
        ascii_mask,
    }
}

/// Normalize a query with the same rules used for candidate text.
pub(crate) fn normalize_query(query: &str, config: Normalization) -> String {
    let mut normalized = String::new();
    normalize_query_into(query, config, &mut normalized);
    normalized
}

/// Normalizes into caller-owned storage so expansion-heavy compilation can
/// reuse one allocation across candidates.
pub(crate) fn normalize_query_into(query: &str, config: Normalization, normalized: &mut String) {
    normalized.clear();
    normalized.reserve(query.len());
    for (_, cluster) in query.grapheme_indices(true) {
        append_normalized_cluster(cluster, config, |ch| normalized.push(ch));
    }
}

/// Convert normalized character positions back to original UTF-8 ranges.
///
/// Invalid positions are ignored. Ranges are returned in source order and
/// ranges that overlap or touch are coalesced. Since every source range comes
/// from `grapheme_indices`, no returned range can split an extended grapheme
/// cluster.
pub(crate) fn highlight_ranges(text: &PreparedText, positions: &[usize]) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = positions
        .iter()
        .filter_map(|&position| text.chars.get(position))
        .map(|prepared| prepared.source.start..prepared.source.end)
        .collect();

    if ranges.len() < 2 {
        return ranges;
    }

    ranges.sort_unstable_by_key(|range| (range.start, range.end));

    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }

    merged
}

/// Apply the selected Unicode transformations to one extended grapheme
/// cluster, invoking `emit` once per resulting character.
///
/// Keeping this as a generic callback avoids an intermediate `String`/`Vec`
/// for both query normalization and prepared candidate text.
fn append_normalized_cluster<F>(cluster: &str, config: Normalization, mut emit: F)
where
    F: FnMut(char),
{
    if config.width_equivalent && cluster.chars().all(is_width_character) {
        append_normalized_chars(cluster.nfkc(), config, &mut emit);
    } else {
        append_normalized_chars(cluster.nfc(), config, &mut emit);
    }
}

fn is_width_character(ch: char) -> bool {
    matches!(ch, '\u{3000}' | '\u{ff00}'..='\u{ffef}') || is_combining_mark(ch)
}

fn append_normalized_chars<I, F>(chars: I, config: Normalization, emit: &mut F)
where
    I: Iterator<Item = char>,
    F: FnMut(char),
{
    if config.case_sensitive {
        for ch in chars {
            emit(normalize_kana(ch, config.kana_equivalent));
        }
    } else {
        // Lowercasing may produce more than one character. Recompose that
        // stream so the result remains NFC/NFKC even for such mappings as a
        // decomposed uppercase character becoming a composable lowercase one.
        for lower in chars.flat_map(char::to_lowercase).nfc() {
            emit(normalize_kana(lower, config.kana_equivalent));
        }
    }
}

fn normalize_kana(ch: char, kana_equivalent: bool) -> char {
    if kana_equivalent && ('\u{30a1}'..='\u{30f6}').contains(&ch) {
        // Hiragana and the basic katakana block are offset by U+0060. Keep
        // half-width katakana distinct unless width equivalence is requested;
        // NFKC has already expanded it before this function is called.
        char::from_u32(ch as u32 - 0x60).unwrap_or(ch)
    } else {
        ch
    }
}

fn boundary_kind(previous: Option<&str>, current: &str, next: Option<&str>) -> Boundary {
    let current = current.chars().find(|&ch| !is_combining_mark(ch));
    let Some(previous) = previous else {
        return current.map_or(Boundary::None, |_| Boundary::Word);
    };

    let previous = previous.chars().rev().find(|&ch| !is_combining_mark(ch));

    let next = next.and_then(|cluster| cluster.chars().find(|&ch| !is_combining_mark(ch)));

    match (previous, current, next) {
        (Some(previous), Some(current), _)
            if current.is_uppercase() && (is_separator(previous) || previous.is_lowercase()) =>
        {
            Boundary::Uppercase
        }
        (Some(previous), Some(current), Some(next))
            if previous.is_uppercase() && current.is_uppercase() && next.is_lowercase() =>
        {
            Boundary::Uppercase
        }
        (Some(previous), Some(_), _) if is_separator(previous) => Boundary::Word,
        // An all-mark cluster is unusual but still follows a separator-like
        // source position rather than creating a false camel-case boundary.
        _ => Boundary::None,
    }
}

fn is_separator(ch: char) -> bool {
    // Slash and backslash are called out explicitly because path boundaries
    // are useful even when the surrounding text is otherwise word-like.
    ch.is_whitespace() || matches!(ch, '/' | '\\') || !ch.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Normalization {
        Normalization {
            case_sensitive: false,
            kana_equivalent: true,
            width_equivalent: false,
        }
    }

    #[test]
    fn normalizes_nfc_case_and_kana() {
        assert_eq!(normalize_query("E\u{301} カタカナ", config()), "é かたかな");
    }

    #[test]
    fn width_folding_does_not_fold_unrelated_compatibility_characters() {
        let mut width = config();
        width.width_equivalent = true;

        assert_eq!(normalize_query("Ａ ｶﾞ ①", width), "a が ①");
    }

    #[test]
    fn maps_every_normalized_character_to_a_whole_source_grapheme() {
        let prepared = prepare("e\u{301} 👩‍💻 ﬃ".to_owned(), config());

        assert_eq!(
            prepared
                .chars
                .iter()
                .map(|item| item.ch)
                .collect::<String>(),
            "é 👩‍💻 ﬃ"
        );
        assert_eq!(prepared.chars[0].source, 0..3);
        assert_eq!(prepared.chars[2].source, 4..15);
        assert_eq!(
            prepared
                .chars
                .iter()
                .find(|item| item.ch == 'ﬃ')
                .expect("ligature")
                .source,
            16..19
        );
        assert_eq!(prepared.chars[0].boundary, Boundary::Word);
        assert_eq!(prepared.chars[1].boundary, Boundary::None);
        assert_eq!(prepared.chars[2].boundary, Boundary::Word);
    }

    #[test]
    fn records_word_camel_and_path_boundaries() {
        let prepared = prepare("foo bar/bazQux".to_owned(), config());
        let boundaries: Vec<char> = prepared
            .chars
            .iter()
            .filter(|item| item.boundary != Boundary::None)
            .map(|item| item.ch)
            .collect();

        assert_eq!(boundaries, ['f', 'b', 'b', 'q']);
        assert_eq!(
            prepared
                .chars
                .iter()
                .find(|item| item.ch == 'q')
                .expect("camel boundary")
                .boundary,
            Boundary::Uppercase
        );
    }

    #[test]
    fn records_the_word_after_an_uppercase_acronym() {
        let prepared = prepare("HTTPServer snake_case".to_owned(), config());
        let boundaries: Vec<(char, Boundary)> = prepared
            .chars
            .iter()
            .filter(|item| item.boundary != Boundary::None)
            .map(|item| (item.ch, item.boundary))
            .collect();

        assert_eq!(
            boundaries,
            [
                ('h', Boundary::Word),
                ('s', Boundary::Uppercase),
                ('s', Boundary::Word),
                ('c', Boundary::Word),
            ]
        );
    }

    #[test]
    fn highlights_are_sorted_merged_and_grapheme_safe() {
        let prepared = prepare("a\u{301}bcde".to_owned(), config());

        assert_eq!(highlight_ranges(&prepared, &[3, 0, 1, 2, 99]), vec![0..6]);
        assert_eq!(highlight_ranges(&prepared, &[0]), vec![0..3]);
    }
}
