//! Candidate-side Japanese readings for the sample CLI.
//!
//! The original stem is searchable before this provider runs.  A dictionary
//! miss therefore leaves literal matching intact rather than inventing a
//! pronunciation for an unknown name.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use kasane_engine::{
    CandidateText, Confidence, OriginSpan, ProviderIdentity, RepresentationError,
    RepresentationInput, RepresentationKind, RepresentationLimits, RepresentationProvider,
    RomajiConversionSpan, romanize_standard_reading,
};
use lindera::dictionary::load_dictionary;
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use lindera::worker::SegmentWorker;

const STEM_FIELD: &str = "stem";
const MAX_STEM_BYTES: usize = 512;
const MAX_REPRESENTATIONS: usize = 8;
const DICTIONARY_VERSION: &str = "ipadic-6.0.0";
const READING_RULES_VERSION: &str = "kana-romaji-v2";
const DEFAULT_CACHE_ENTRIES: usize = 4_096;
const DEFAULT_CACHE_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

struct StemPiece {
    source_range: Range<usize>,
    reading: Option<String>,
    has_han: bool,
}

enum StemPieces {
    Owned(Vec<StemPiece>),
    Cached(Arc<Vec<StemPiece>>),
}

impl StemPieces {
    fn as_slice(&self) -> &[StemPiece] {
        match self {
            Self::Owned(pieces) => pieces,
            Self::Cached(pieces) => pieces,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StemCacheDiagnostics {
    pub hits: usize,
    pub misses: usize,
    pub evictions: usize,
    pub entries: usize,
    pub retained_payload_bytes_lower_bound: usize,
}

struct StemCache {
    max_entries: usize,
    max_payload_bytes: usize,
    entries: HashMap<Arc<str>, (Arc<Vec<StemPiece>>, usize)>,
    insertion_order: VecDeque<Arc<str>>,
    diagnostics: StemCacheDiagnostics,
}

impl StemCache {
    fn new(max_entries: usize, max_payload_bytes: usize) -> Self {
        Self {
            max_entries,
            max_payload_bytes,
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
            diagnostics: StemCacheDiagnostics::default(),
        }
    }

    fn enabled(&self) -> bool {
        self.max_entries > 0 && self.max_payload_bytes > 0
    }

    fn insert(&mut self, stem: &str, pieces: Arc<Vec<StemPiece>>) {
        let payload_bytes = stem.len()
            + pieces.capacity() * std::mem::size_of::<StemPiece>()
            + pieces
                .iter()
                .filter_map(|piece| piece.reading.as_ref())
                .map(String::capacity)
                .sum::<usize>();
        if payload_bytes > self.max_payload_bytes || self.entries.contains_key(stem) {
            return;
        }
        while self.entries.len() >= self.max_entries
            || self
                .diagnostics
                .retained_payload_bytes_lower_bound
                .saturating_add(payload_bytes)
                > self.max_payload_bytes
        {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some((_, bytes)) = self.entries.remove(oldest.as_ref()) {
                self.diagnostics.retained_payload_bytes_lower_bound = self
                    .diagnostics
                    .retained_payload_bytes_lower_bound
                    .saturating_sub(bytes);
                self.diagnostics.evictions += 1;
            }
        }
        let key: Arc<str> = Arc::from(stem);
        self.insertion_order.push_back(Arc::clone(&key));
        self.entries.insert(key, (pieces, payload_bytes));
        self.diagnostics.entries = self.entries.len();
        self.diagnostics.retained_payload_bytes_lower_bound += payload_bytes;
    }
}

pub struct JapaneseReadingProvider {
    identity: ProviderIdentity,
    worker: Mutex<SegmentWorker>,
    cache: Mutex<StemCache>,
}

impl JapaneseReadingProvider {
    pub fn new() -> Result<Self, String> {
        Self::with_cache_limits(DEFAULT_CACHE_ENTRIES, DEFAULT_CACHE_PAYLOAD_BYTES)
    }

    /// Use zero limits to compare the uncached provider on the same workload.
    pub fn with_cache_limits(max_entries: usize, max_payload_bytes: usize) -> Result<Self, String> {
        let dictionary = load_dictionary("embedded://ipadic")
            .map_err(|error| format!("cannot load embedded IPADIC: {error}"))?;
        let segmenter = Segmenter::new(Mode::Normal, dictionary, None)
            .keep_whitespace(true)
            .max_grouping_len(Some(24));
        let identity = ProviderIdentity::new(
            "lindera-ipadic-stem",
            format!(
                "lindera-{}-{DICTIONARY_VERSION}-{READING_RULES_VERSION}",
                lindera::get_version()
            ),
            1,
        )
        .map_err(|error| format!("invalid reading provider identity: {error}"))?;
        Ok(Self {
            identity,
            worker: Mutex::new(segmenter.into_worker()),
            cache: Mutex::new(StemCache::new(max_entries, max_payload_bytes)),
        })
    }

    #[allow(dead_code)] // The benchmark includes this module; the CLI only consumes representations.
    pub fn cache_diagnostics(&self) -> Result<StemCacheDiagnostics, String> {
        self.cache
            .lock()
            .map(|cache| cache.diagnostics)
            .map_err(|error| error.to_string())
    }

    fn pieces(&self, stem: &str) -> Result<StemPieces, RepresentationError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|error| provider_error(error.to_string()))?;
        if !cache.enabled() {
            drop(cache);
            return self.parse_pieces(stem).map(StemPieces::Owned);
        }
        if let Some((pieces, _)) = cache.entries.get(stem).cloned() {
            cache.diagnostics.hits += 1;
            return Ok(StemPieces::Cached(pieces));
        }
        cache.diagnostics.misses += 1;
        drop(cache);
        let pieces = Arc::new(self.parse_pieces(stem)?);
        self.cache
            .lock()
            .map_err(|error| provider_error(error.to_string()))?
            .insert(stem, Arc::clone(&pieces));
        Ok(StemPieces::Cached(pieces))
    }

    fn parse_pieces(&self, stem: &str) -> Result<Vec<StemPiece>, RepresentationError> {
        let mut worker = self
            .worker
            .lock()
            .map_err(|error| provider_error(error.to_string()))?;
        let mut tokens = worker
            .segment(stem)
            .map_err(|error| provider_error(error.to_string()))?;
        let mut pieces = Vec::with_capacity(tokens.len());
        for token in &mut tokens {
            let source_range = token.byte_start..token.byte_end;
            let Some(surface) = stem.get(source_range.clone()) else {
                return Ok(Vec::new());
            };
            if surface != token.surface.as_ref() {
                return Ok(Vec::new());
            }
            let has_han = contains_han(surface);
            let reading = if has_han {
                if token.word_id.is_unknown() {
                    None
                } else {
                    token
                        .get("reading")
                        .filter(|reading| credible_kana_reading(reading))
                        .map(katakana_to_hiragana)
                }
            } else {
                Some(katakana_to_hiragana(surface))
            };
            pieces.push(StemPiece {
                source_range,
                reading,
                has_han,
            });
        }
        Ok(pieces)
    }
}

impl RepresentationProvider for JapaneseReadingProvider {
    fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let stem = candidate.text();
        if candidate.field_id().as_str() != STEM_FIELD
            || stem.is_empty()
            || stem.len() > MAX_STEM_BYTES
            || !contains_han(stem)
        {
            return Ok(Vec::new());
        }

        let cached_pieces = self.pieces(stem)?;
        let pieces = cached_pieces.as_slice();

        let mut result = Vec::new();
        let mut full_text = String::new();
        let mut full_origins = Vec::new();
        let mut covered = 0;
        let mut all_readable = true;
        let mut known_han_tokens = 0;
        for piece in pieces {
            let source_range = &piece.source_range;
            let reading = &piece.reading;
            let has_han = piece.has_han;
            if source_range.start != covered {
                all_readable = false;
            }
            covered = source_range.end;
            match reading {
                Some(reading) if !reading.is_empty() => {
                    if has_han {
                        known_han_tokens += 1;
                    }
                    let representation_range = full_text.len()..full_text.len() + reading.len();
                    full_text.push_str(reading);
                    full_origins.push(OriginSpan::new(
                        candidate.field_id().clone(),
                        candidate.value_index(),
                        source_range.clone(),
                        representation_range,
                    ));
                }
                _ => all_readable = false,
            }
        }
        if covered != stem.len() {
            all_readable = false;
        }

        if all_readable && known_han_tokens > 0 && full_text != stem {
            let confidence = Confidence::from_percent(90)?;
            let full = RepresentationInput::new(
                RepresentationKind::ReadingKana,
                full_text.clone(),
                full_origins.clone(),
                self.identity.clone(),
                confidence,
                180,
            );
            if full
                .validate(candidate, RepresentationLimits::default())
                .is_ok()
            {
                result.push(full);
                for spelling in romanize_standard_reading(&full_text) {
                    let roman = RepresentationInput::new(
                        RepresentationKind::ReadingRomaji,
                        spelling.text(),
                        roman_origins(&full_origins, spelling.spans()),
                        self.identity.clone(),
                        Confidence::from_percent(87)?,
                        250,
                    );
                    if roman
                        .validate(candidate, RepresentationLimits::default())
                        .is_ok()
                    {
                        result.push(roman);
                    }
                }
            }
        }

        // A known component may still be useful when another kanji token has
        // no credible reading. Keep the full reading and its two typing paths
        // first; component readings use the remaining representation slots.
        for piece in pieces {
            if result.len() >= MAX_REPRESENTATIONS || !piece.has_han {
                continue;
            }
            let Some(reading) = &piece.reading else {
                continue;
            };
            let source_range = &piece.source_range;
            if reading.as_str() == &stem[source_range.clone()] {
                continue;
            }
            let token_representation = RepresentationInput::new(
                RepresentationKind::ReadingKana,
                reading.clone(),
                vec![OriginSpan::new(
                    candidate.field_id().clone(),
                    candidate.value_index(),
                    source_range.clone(),
                    0..reading.len(),
                )],
                self.identity.clone(),
                Confidence::from_percent(88)?,
                230,
            );
            if token_representation
                .validate(candidate, RepresentationLimits::default())
                .is_ok()
                && !result.iter().any(|existing| {
                    existing.text() == token_representation.text()
                        && existing.origins() == token_representation.origins()
                })
            {
                result.push(token_representation);
            }
        }
        Ok(result)
    }
}

fn roman_origins(
    kana_origins: &[OriginSpan],
    roman_spans: &[RomajiConversionSpan],
) -> Vec<OriginSpan> {
    kana_origins
        .iter()
        .filter_map(|origin| {
            let kana = origin.representation_byte_range();
            let mut overlapping = roman_spans.iter().filter(|span| {
                let source = span.reading_byte_range();
                source.start < kana.end && kana.start < source.end
            });
            let first = overlapping.next()?;
            let mut start = first.roman_byte_range().start;
            let mut end = first.roman_byte_range().end;
            for span in overlapping {
                start = start.min(span.roman_byte_range().start);
                end = end.max(span.roman_byte_range().end);
            }
            Some(OriginSpan::new(
                origin.field_id().clone(),
                origin.value_index(),
                origin.source_byte_range().clone(),
                start..end,
            ))
        })
        .collect()
}

fn provider_error(message: String) -> RepresentationError {
    RepresentationError::ProviderFailure {
        provider: "lindera-ipadic-stem".to_owned(),
        message,
    }
}

/// Fast admission check used before enqueuing expensive dictionary work.
pub(crate) fn contains_han(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
                | 0x20000..=0x2FA1F
        )
    })
}

fn credible_kana_reading(reading: &str) -> bool {
    !reading.is_empty()
        && reading.chars().all(|ch| {
            matches!(
                ch as u32,
                0x3041..=0x3096 | 0x30A1..=0x30FA | 0x30FC
            )
        })
}

fn katakana_to_hiragana(text: &str) -> String {
    text.chars()
        .map(|ch| match ch as u32 {
            0x30A1..=0x30F6 => char::from_u32(ch as u32 - 0x60).unwrap_or(ch),
            _ => ch,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kasane_engine::FieldId;

    fn readings(stem: &str) -> Vec<RepresentationInput> {
        let provider = JapaneseReadingProvider::new().expect("embedded dictionary");
        let field = FieldId::new(STEM_FIELD);
        provider
            .representations(CandidateText::new(&field, 0, stem))
            .expect("reading analysis")
    }

    #[test]
    fn konkai_reading_points_back_to_original_kanji() {
        let representations = readings("今回");
        let full = representations
            .iter()
            .find(|representation| representation.text() == "こんかい")
            .expect("今回 has the こんかい reading");
        assert_eq!(full.kind(), RepresentationKind::ReadingKana);
        assert_eq!(full.origins()[0].source_byte_range(), &(0.."今回".len()));
        assert_eq!(
            full.origins()[0].representation_byte_range(),
            &(0.."こんかい".len())
        );
    }

    #[test]
    fn repeated_stem_uses_cache_but_rebinds_every_origin_to_the_current_value() {
        let provider =
            JapaneseReadingProvider::with_cache_limits(8, 64 * 1024).expect("embedded dictionary");
        let field = FieldId::new(STEM_FIELD);
        let first = provider
            .representations(CandidateText::new(&field, 0, "消化器内科"))
            .expect("first reading");
        let second = provider
            .representations(CandidateText::new(&field, 1, "消化器内科"))
            .expect("cached reading");
        assert_eq!(
            first
                .iter()
                .map(RepresentationInput::text)
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(RepresentationInput::text)
                .collect::<Vec<_>>()
        );
        assert!(
            first
                .iter()
                .flat_map(RepresentationInput::origins)
                .all(|origin| origin.value_index() == 0)
        );
        assert!(
            second
                .iter()
                .flat_map(RepresentationInput::origins)
                .all(|origin| origin.value_index() == 1)
        );
        let stats = provider.cache_diagnostics().expect("cache stats");
        assert_eq!((stats.hits, stats.misses, stats.entries), (1, 1, 1));
    }

    #[test]
    fn cache_is_bounded_and_a_new_provider_starts_with_a_new_namespace() {
        let field = FieldId::new(STEM_FIELD);
        let provider =
            JapaneseReadingProvider::with_cache_limits(1, 64 * 1024).expect("embedded dictionary");
        for stem in ["今回", "東京", "今回"] {
            provider
                .representations(CandidateText::new(&field, 0, stem))
                .expect("reading");
        }
        let stats = provider.cache_diagnostics().expect("cache stats");
        assert_eq!(
            (stats.hits, stats.misses, stats.evictions, stats.entries),
            (0, 3, 2, 1)
        );
        let next = JapaneseReadingProvider::with_cache_limits(1, 64 * 1024)
            .expect("new provider namespace");
        assert_eq!(next.cache_diagnostics().expect("new cache").entries, 0);
    }

    #[test]
    fn compound_reading_keeps_order_and_source_ranges() {
        let stem = "消化器内科";
        let representations = readings(stem);
        let full = representations
            .iter()
            .find(|representation| representation.text() == "しょうかきないか")
            .expect("compound reading");
        assert_eq!(full.origins().first().unwrap().source_byte_range().start, 0);
        assert_eq!(
            full.origins().last().unwrap().source_byte_range().end,
            stem.len()
        );
        assert!(full.origins().windows(2).all(|pair| {
            pair[0].source_byte_range().end == pair[1].source_byte_range().start
                && pair[0].representation_byte_range().end
                    == pair[1].representation_byte_range().start
        }));
    }

    #[test]
    fn provider_registers_two_full_key_paths_with_original_ranges() {
        let stem = "消化器内科";
        let representations = readings(stem);
        let roman = representations
            .iter()
            .filter(|representation| representation.kind() == RepresentationKind::ReadingRomaji)
            .collect::<Vec<_>>();
        assert_eq!(
            roman
                .iter()
                .map(|representation| representation.text())
                .collect::<Vec<_>>(),
            ["syoukakinaika", "shoukakinaika"]
        );
        for representation in roman {
            assert_eq!(
                representation.provider().version(),
                representations[0].provider().version()
            );
            assert_eq!(
                representation
                    .origins()
                    .first()
                    .unwrap()
                    .source_byte_range()
                    .start,
                0
            );
            assert_eq!(
                representation
                    .origins()
                    .last()
                    .unwrap()
                    .source_byte_range()
                    .end,
                stem.len()
            );
            assert_eq!(
                representation
                    .origins()
                    .first()
                    .unwrap()
                    .representation_byte_range()
                    .start,
                0
            );
            assert_eq!(
                representation
                    .origins()
                    .last()
                    .unwrap()
                    .representation_byte_range()
                    .end,
                representation.text().len()
            );
            assert!(representation.origins().windows(2).all(|pair| {
                pair[0].source_byte_range().end == pair[1].source_byte_range().start
                    && pair[0].representation_byte_range().end
                        == pair[1].representation_byte_range().start
            }));
        }
        assert!(representations.len() <= MAX_REPRESENTATIONS);
    }

    #[test]
    fn mixed_alpha_suffix_is_literal_and_protected_suffix_has_no_typing_path() {
        let mixed = readings("東京CT");
        assert!(mixed.iter().any(|representation| {
            representation.kind() == RepresentationKind::ReadingRomaji
                && representation.text() == "toukyouCT"
        }));
        for stem in ["今回2mg", "今回+C++"] {
            let representations = readings(stem);
            assert!(representations.iter().all(|representation| {
                representation.kind() != RepresentationKind::ReadingRomaji
            }));
        }
    }

    #[test]
    fn full_reading_and_key_paths_survive_component_slot_pressure() {
        let stem = "消化器内科東京都庁山田太郎心不全桜町";
        let representations = readings(stem);
        assert_eq!(representations.len(), MAX_REPRESENTATIONS);
        assert!(representations.iter().any(|representation| {
            representation.kind() == RepresentationKind::ReadingKana
                && representation
                    .origins()
                    .first()
                    .is_some_and(|first| first.source_byte_range().start == 0)
                && representation
                    .origins()
                    .last()
                    .is_some_and(|last| last.source_byte_range().end == stem.len())
        }));
        assert!(representations.iter().any(|representation| {
            representation.kind() == RepresentationKind::ReadingRomaji
                && representation
                    .origins()
                    .first()
                    .is_some_and(|first| first.source_byte_range().start == 0)
                && representation
                    .origins()
                    .last()
                    .is_some_and(|last| last.source_byte_range().end == stem.len())
        }));
    }

    #[test]
    fn numeric_and_symbol_spans_keep_exact_spelling() {
        for stem in ["今回2mg", "今回+C++"] {
            let representations = readings(stem);
            let full = representations
                .iter()
                .find(|representation| representation.text().starts_with("こんかい"))
                .expect("known kanji reading");
            let suffix = stem.strip_prefix("今回").unwrap();
            assert!(full.text().ends_with(suffix));
            assert_eq!(
                full.origins().last().unwrap().source_byte_range().end,
                stem.len()
            );
        }
    }

    #[test]
    fn unknown_kanji_and_other_fields_do_not_get_guessed_readings() {
        let provider = JapaneseReadingProvider::new().expect("embedded dictionary");
        let field = FieldId::new(STEM_FIELD);
        let unknown = "𪚥𪚥";
        assert!(
            provider
                .representations(CandidateText::new(&field, 0, unknown))
                .unwrap()
                .is_empty()
        );
        let path = FieldId::new("path");
        assert!(
            provider
                .representations(CandidateText::new(&path, 0, "今回"))
                .unwrap()
                .is_empty()
        );
        assert!(readings("konkai").is_empty());
    }
}
