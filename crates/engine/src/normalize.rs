use std::ops::Range;
use std::sync::Arc;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

use crate::model::Normalization;

const RELATED_VIEW_SEARCH_WORK_LIMIT: usize = 1024 * 1024;
const RELATED_VIEW_MATCH_LIMIT: usize = 16;

/// A character in the normalized search representation.
///
/// `source` always covers a complete extended grapheme cluster in `original`.
/// This lets callers use normalized character positions for matching while
/// still producing display ranges in the original UTF-8 string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedChar {
    pub(crate) ch: char,
    pub(crate) source: SourceRange,
    pub(crate) boundary: Boundary,
}

/// A UTF-8 byte range stored compactly, so that a `PreparedChar` is 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceRange {
    start: u32,
    end: u32,
}

impl SourceRange {
    pub(crate) fn new(start: usize, end: usize) -> Self {
        let compact = |offset: usize| {
            u32::try_from(offset).expect("prepared text exceeds the 4 GiB compact offset limit")
        };
        Self {
            start: compact(start),
            end: compact(end),
        }
    }

    pub(crate) const fn start(self) -> usize {
        self.start as usize
    }

    pub(crate) const fn end(self) -> usize {
        self.end as usize
    }

    #[cfg(test)]
    pub(crate) const fn as_range(self) -> Range<usize> {
        self.start()..self.end()
    }
}

/// The bit a character contributes to the necessary-condition masks of
/// prepared text and query graphs, which must agree. Non-ASCII characters are
/// folded onto the ASCII control range; a collision only weakens the filter.
pub(crate) fn char_bit(ch: char) -> u128 {
    let code = ch as u32;
    1u128 << if ch.is_ascii() { code } else { code & 31 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boundary {
    None,
    Word,
    Uppercase,
}

/// Search representation of one original string.
#[derive(Debug, Clone)]
pub(crate) struct PreparedText {
    storage: Arc<PreparedTextStorage>,
    original_range: Range<usize>,
    char_range: Range<usize>,
    pub(crate) char_mask: u128,
}

#[derive(Debug)]
struct PreparedTextStorage {
    original: String,
    chars: Vec<PreparedChar>,
}

impl PartialEq for PreparedText {
    fn eq(&self, other: &Self) -> bool {
        self.original() == other.original()
            && self.char_mask == other.char_mask
            && self.chars().len() == other.chars().len()
            && self.chars().iter().zip(other.chars()).all(|(left, right)| {
                left.ch == right.ch
                    && left.boundary == right.boundary
                    && self.local_source(left) == other.local_source(right)
            })
    }
}

impl Eq for PreparedText {}

impl PreparedText {
    pub(crate) fn original(&self) -> &str {
        &self.storage.original[self.original_range.clone()]
    }

    pub(crate) fn chars(&self) -> &[PreparedChar] {
        &self.storage.chars[self.char_range.clone()]
    }

    pub(crate) fn local_source(&self, ch: &PreparedChar) -> Range<usize> {
        ch.source.start() - self.original_range.start..ch.source.end() - self.original_range.start
    }

    pub(crate) fn absolute_source(&self, local: &Range<usize>) -> Range<usize> {
        self.original_range.start + local.start..self.original_range.start + local.end
    }

    pub(crate) fn storage_id(&self) -> usize {
        Arc::as_ptr(&self.storage) as usize
    }

    pub(crate) fn storage_original_capacity(&self) -> usize {
        self.storage.original.capacity()
    }

    pub(crate) fn storage_char_capacity(&self) -> usize {
        self.storage.chars.capacity()
    }

    pub(crate) const fn storage_header_bytes(&self) -> usize {
        std::mem::size_of::<PreparedTextStorage>()
    }

    pub(crate) fn view(&self, local_range: Range<usize>) -> Option<Self> {
        if local_range.start > local_range.end
            || local_range.end > self.original().len()
            || !self.original().is_char_boundary(local_range.start)
            || !self.original().is_char_boundary(local_range.end)
        {
            return None;
        }
        let absolute = self.original_range.start + local_range.start
            ..self.original_range.start + local_range.end;
        let start = self
            .storage
            .chars
            .partition_point(|ch| ch.source.end() <= absolute.start);
        let end = self
            .storage
            .chars
            .partition_point(|ch| ch.source.start() < absolute.end);
        if start < self.char_range.start
            || end > self.char_range.end
            || self.storage.chars[start..end]
                .iter()
                .any(|ch| ch.source.start() < absolute.start || ch.source.end() > absolute.end)
        {
            return None;
        }
        let char_mask = self.storage.chars[start..end]
            .iter()
            .fold(0u128, |mask, ch| mask | char_bit(ch.ch));
        Some(Self {
            storage: Arc::clone(&self.storage),
            original_range: absolute,
            char_range: start..end,
            char_mask,
        })
    }
}

/// Prepare an owned string for matching and retain source positions for every
/// normalized character.
pub(crate) fn prepare(original: String, config: Normalization) -> PreparedText {
    let mut chars = Vec::with_capacity(original.chars().count());
    let mut char_mask = 0u128;
    let mut previous_cluster = None;
    let mut clusters = original.grapheme_indices(true).peekable();

    while let Some((start, cluster)) = clusters.next() {
        let end = start + cluster.len();
        let next_cluster = clusters.peek().map(|(_, cluster)| *cluster);
        let boundary = boundary_kind(previous_cluster, cluster, next_cluster);
        let mut first = true;

        append_normalized_cluster(cluster, config, |ch| {
            char_mask |= char_bit(ch);
            chars.push(PreparedChar {
                ch,
                source: SourceRange::new(start, end),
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

    let original_len = original.len();
    let char_len = chars.len();
    PreparedText {
        storage: Arc::new(PreparedTextStorage { original, chars }),
        original_range: 0..original_len,
        char_range: 0..char_len,
        char_mask,
    }
}

/// Prepares related field values and shares immutable original/normalized
/// storage only when an offset view has exactly the same local search meaning
/// as preparing that value independently.
pub(crate) fn prepare_related(values: Vec<String>, config: Normalization) -> Vec<PreparedText> {
    let mut values = values.into_iter().map(Some).collect::<Vec<_>>();
    let mut order = (0..values.len()).collect::<Vec<_>>();
    order.sort_by_key(|&index| {
        (
            std::cmp::Reverse(values[index].as_ref().map_or(0, String::len)),
            index,
        )
    });
    let mut prepared: Vec<Option<PreparedText>> = vec![None; values.len()];
    let mut remaining_search_work = RELATED_VIEW_SEARCH_WORK_LIMIT;

    for index in order {
        let standalone = prepare(
            values[index]
                .take()
                .expect("related value is consumed once"),
            config,
        );
        let mut shared = None;
        for base in prepared.iter().filter_map(Option::as_ref) {
            if base.original().len() < standalone.original().len() {
                continue;
            }
            let search_work = base.original().len();
            if search_work > remaining_search_work {
                continue;
            }
            remaining_search_work -= search_work;
            for (start, _) in base
                .original()
                .match_indices(standalone.original())
                .take(RELATED_VIEW_MATCH_LIMIT)
            {
                let end = start + standalone.original().len();
                let Some(view) = base.view(start..end) else {
                    continue;
                };
                if view == standalone {
                    shared = Some(view);
                    break;
                }
            }
            if shared.is_some() {
                break;
            }
        }
        prepared[index] = Some(shared.unwrap_or(standalone));
    }

    prepared
        .into_iter()
        .map(|value| value.expect("every related value is prepared"))
        .collect()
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
        .filter_map(|&position| text.chars().get(position))
        .map(|prepared| text.local_source(prepared))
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
    // ASCII is invariant under all Unicode normalization forms. Check
    // whole graphemes so a base with combining marks still reaches NFC.
    if cluster.is_ascii() {
        for byte in cluster.bytes() {
            emit(char::from(if config.case_sensitive {
                byte
            } else {
                byte.to_ascii_lowercase()
            }));
        }
    } else if config.width_equivalent && cluster.chars().all(is_width_character) {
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
    fn prepared_characters_stay_compact() {
        assert_eq!(std::mem::size_of::<PreparedChar>(), 16);
        assert_eq!(std::mem::size_of::<SourceRange>(), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    #[should_panic(expected = "4 GiB compact offset limit")]
    fn offsets_past_the_compact_limit_panic() {
        let _ = SourceRange::new(0, u32::MAX as usize + 1);
    }

    #[test]
    fn normalizes_nfc_case_and_kana() {
        assert_eq!(normalize_query("E\u{301} カタカナ", config()), "é かたかな");
    }

    #[test]
    fn ascii_folding_preserves_cluster_spans_and_case_options() {
        for case_sensitive in [false, true] {
            let options = Normalization {
                case_sensitive,
                width_equivalent: true,
                ..config()
            };
            let input = "Z\r\nE\u{301}Ａか";
            let expected = if case_sensitive {
                "Z\r\nÉAか"
            } else {
                "z\r\néaか"
            };
            assert_eq!(normalize_query(input, options), expected);
            let prepared = prepare(input.to_owned(), options);
            assert!(prepared.chars().iter().map(|c| c.ch).eq(expected.chars()));
            assert_eq!(prepared.chars()[1].source.as_range(), 1..3);
            assert_eq!(prepared.chars()[2].source.as_range(), 1..3);
            assert_eq!(prepared.chars()[3].source.as_range(), 3..6);
        }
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
                .chars()
                .iter()
                .map(|item| item.ch)
                .collect::<String>(),
            "é 👩‍💻 ﬃ"
        );
        assert_eq!(prepared.chars()[0].source.as_range(), 0..3);
        assert_eq!(prepared.chars()[2].source.as_range(), 4..15);
        assert_eq!(
            prepared
                .chars()
                .iter()
                .find(|item| item.ch == 'ﬃ')
                .expect("ligature")
                .source
                .as_range(),
            16..19
        );
        assert_eq!(prepared.chars()[0].boundary, Boundary::Word);
        assert_eq!(prepared.chars()[1].boundary, Boundary::None);
        assert_eq!(prepared.chars()[2].boundary, Boundary::Word);
    }

    #[test]
    fn records_word_camel_and_path_boundaries() {
        let prepared = prepare("foo bar/bazQux".to_owned(), config());
        let boundaries: Vec<char> = prepared
            .chars()
            .iter()
            .filter(|item| item.boundary != Boundary::None)
            .map(|item| item.ch)
            .collect();

        assert_eq!(boundaries, ['f', 'b', 'b', 'q']);
        assert_eq!(
            prepared
                .chars()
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
            .chars()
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

    #[test]
    fn related_file_values_share_storage_and_keep_local_search_semantics() {
        let values = [
            "root/000001/project-000001-検索-report.tar.gz",
            "project-000001-検索-report.tar.gz",
            "project-000001-検索-report",
            "000001",
            "gz",
            "tar.gz",
        ]
        .map(str::to_owned)
        .to_vec();
        let prepared = prepare_related(values.clone(), config());
        let storage = prepared[0].storage_id();

        assert!(prepared.iter().all(|value| value.storage_id() == storage));
        for (shared, original) in prepared.iter().zip(values) {
            assert_eq!(shared.original(), original);
            assert_eq!(shared, &prepare(original, config()));
            let positions = (0..shared.chars().len()).collect::<Vec<_>>();
            assert_eq!(
                highlight_ranges(shared, &positions),
                vec![0..shared.original().len()]
            );
        }
    }

    #[test]
    fn related_values_do_not_share_when_the_offset_changes_a_word_boundary() {
        let prepared = prepare_related(vec!["xfoobar".to_owned(), "foobar".to_owned()], config());

        assert_ne!(prepared[0].storage_id(), prepared[1].storage_id());
        assert_eq!(prepared[1], prepare("foobar".to_owned(), config()));
    }
}
