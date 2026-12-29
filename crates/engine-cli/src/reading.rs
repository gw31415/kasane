//! Candidate-side Japanese readings for the sample CLI.
//!
//! The original stem is searchable before this provider runs.  A dictionary
//! miss therefore leaves literal matching intact rather than inventing a
//! pronunciation for an unknown name.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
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
use unicode_segmentation::UnicodeSegmentation;

const STEM_FIELD: &str = "stem";
const NAME_FIELD: &str = "name";
const PARENT_FIELD: &str = "parent";
const MAX_STEM_BYTES: usize = 512;
const LONG_NAME_WINDOW_STRIDE_BYTES: usize = MAX_STEM_BYTES - 64;
const MAX_LONG_NAME_HAN_WINDOWS: usize = 28;
const MAX_LONG_NAME_TAIL_TOKEN_WINDOWS: usize = 4;
const MAX_LONG_REPRESENTATION_ORIGINS: usize = 64;
const MAX_REPRESENTATIONS: usize = 8;
const MAX_ADDITIONAL_FIELD_REPRESENTATIONS: usize = 3;
const DICTIONARY_VERSION: &str = "ipadic-6.0.0";
const READING_RULES_VERSION: &str = "kana-romaji-fields-v7";
const DEFAULT_CACHE_ENTRIES: usize = 4_096;
const DEFAULT_CACHE_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_PARENT_CACHE_ENTRIES: usize = 256;
const DEFAULT_PARENT_CACHE_PAYLOAD_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingScore {
    pub confidence_percent: u8,
    pub cost: u32,
}

impl ReadingScore {
    pub const fn new(confidence_percent: u8, cost: u32) -> Self {
        Self {
            confidence_percent,
            cost,
        }
    }
}

/// Uncalibrated provider weights kept in one versioned profile so benchmarks
/// can sweep them without changing tokenization or reading generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingScoreProfile {
    pub full_kana: ReadingScore,
    pub full_romaji: ReadingScore,
    pub full_mixed: ReadingScore,
    pub token_kana: ReadingScore,
    pub token_romaji: ReadingScore,
    pub mixed_romaji: ReadingScore,
}

impl ReadingScoreProfile {
    #[allow(dead_code)] // Used by tests and score-sensitivity benchmarks.
    pub const fn uniform(confidence_percent: u8, cost: u32) -> Self {
        let score = ReadingScore::new(confidence_percent, cost);
        Self {
            full_kana: score,
            full_romaji: score,
            full_mixed: score,
            token_kana: score,
            token_romaji: score,
            mixed_romaji: score,
        }
    }

    fn version_suffix(self) -> String {
        format!(
            "fk{}-{}-fr{}-{}-fm{}-{}-tk{}-{}-tr{}-{}-mr{}-{}",
            self.full_kana.confidence_percent,
            self.full_kana.cost,
            self.full_romaji.confidence_percent,
            self.full_romaji.cost,
            self.full_mixed.confidence_percent,
            self.full_mixed.cost,
            self.token_kana.confidence_percent,
            self.token_kana.cost,
            self.token_romaji.confidence_percent,
            self.token_romaji.cost,
            self.mixed_romaji.confidence_percent,
            self.mixed_romaji.cost,
        )
    }

    fn validate(self) -> Result<Self, String> {
        for (name, score) in [
            ("full_kana", self.full_kana),
            ("full_romaji", self.full_romaji),
            ("full_mixed", self.full_mixed),
            ("token_kana", self.token_kana),
            ("token_romaji", self.token_romaji),
            ("mixed_romaji", self.mixed_romaji),
        ] {
            if score.confidence_percent > 100 {
                return Err(format!(
                    "reading score {name} confidence must be between 0 and 100 percent"
                ));
            }
        }
        Ok(self)
    }
}

impl Default for ReadingScoreProfile {
    fn default() -> Self {
        Self {
            full_kana: ReadingScore::new(90, 180),
            full_romaji: ReadingScore::new(87, 250),
            full_mixed: ReadingScore::new(80, 320),
            token_kana: ReadingScore::new(88, 230),
            token_romaji: ReadingScore::new(84, 270),
            mixed_romaji: ReadingScore::new(76, 340),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadingSelectionDiagnostics {
    pub long_field_values: usize,
    pub field_regions_limited: usize,
    pub representations_omitted: usize,
    pub han_windows_omitted: usize,
    pub oversize_graphemes_omitted: usize,
    pub span_heavy_paths_skipped: usize,
}

#[derive(Default)]
struct ReadingSelectionCounters {
    long_field_values: AtomicUsize,
    field_regions_limited: AtomicUsize,
    representations_omitted: AtomicUsize,
    han_windows_omitted: AtomicUsize,
    oversize_graphemes_omitted: AtomicUsize,
    span_heavy_paths_skipped: AtomicUsize,
}

impl ReadingSelectionCounters {
    fn snapshot(&self) -> ReadingSelectionDiagnostics {
        ReadingSelectionDiagnostics {
            long_field_values: self.long_field_values.load(Ordering::Relaxed),
            field_regions_limited: self.field_regions_limited.load(Ordering::Relaxed),
            representations_omitted: self.representations_omitted.load(Ordering::Relaxed),
            han_windows_omitted: self.han_windows_omitted.load(Ordering::Relaxed),
            oversize_graphemes_omitted: self.oversize_graphemes_omitted.load(Ordering::Relaxed),
            span_heavy_paths_skipped: self.span_heavy_paths_skipped.load(Ordering::Relaxed),
        }
    }
}

struct StemPiece {
    source_range: Range<usize>,
    reading: Option<String>,
    has_han: bool,
}

struct MixedRomanTemplate {
    text: String,
    representation_ranges: Vec<Range<usize>>,
}

struct StemAnalysis {
    pieces: Vec<StemPiece>,
    mixed_roman: Vec<MixedRomanTemplate>,
}

enum StemAnalysisView {
    Owned(StemAnalysis),
    Cached(Arc<StemAnalysis>),
}

impl StemAnalysisView {
    fn as_ref(&self) -> &StemAnalysis {
        match self {
            Self::Owned(analysis) => analysis,
            Self::Cached(analysis) => analysis,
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
    entries: HashMap<Arc<str>, (Arc<StemAnalysis>, usize)>,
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

    fn insert(&mut self, stem: &str, analysis: Arc<StemAnalysis>) {
        let payload_bytes = stem.len()
            + analysis.pieces.capacity() * std::mem::size_of::<StemPiece>()
            + analysis
                .pieces
                .iter()
                .filter_map(|piece| piece.reading.as_ref())
                .map(String::capacity)
                .sum::<usize>()
            + analysis.mixed_roman.capacity() * std::mem::size_of::<MixedRomanTemplate>()
            + analysis
                .mixed_roman
                .iter()
                .map(|template| {
                    template.text.capacity()
                        + template.representation_ranges.capacity()
                            * std::mem::size_of::<Range<usize>>()
                })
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
        self.entries.insert(key, (analysis, payload_bytes));
        self.diagnostics.entries = self.entries.len();
        self.diagnostics.retained_payload_bytes_lower_bound += payload_bytes;
    }
}

pub struct JapaneseReadingProvider {
    identity: ProviderIdentity,
    scores: ReadingScoreProfile,
    worker: Mutex<SegmentWorker>,
    cache: Mutex<StemCache>,
    parent_cache: Mutex<StemCache>,
    selection: ReadingSelectionCounters,
}

impl JapaneseReadingProvider {
    pub fn new() -> Result<Self, String> {
        Self::with_cache_limits(DEFAULT_CACHE_ENTRIES, DEFAULT_CACHE_PAYLOAD_BYTES)
    }

    #[allow(dead_code)] // Used by score-sensitivity benchmarks and tests.
    pub fn with_score_profile(scores: ReadingScoreProfile) -> Result<Self, String> {
        Self::with_cache_limits_and_score_profile(
            DEFAULT_CACHE_ENTRIES,
            DEFAULT_CACHE_PAYLOAD_BYTES,
            scores,
        )
    }

    /// Use zero limits to compare the uncached provider on the same workload.
    pub fn with_cache_limits(max_entries: usize, max_payload_bytes: usize) -> Result<Self, String> {
        Self::with_cache_limits_and_score_profile(
            max_entries,
            max_payload_bytes,
            ReadingScoreProfile::default(),
        )
    }

    fn with_cache_limits_and_score_profile(
        max_entries: usize,
        max_payload_bytes: usize,
        scores: ReadingScoreProfile,
    ) -> Result<Self, String> {
        let scores = scores.validate()?;
        let dictionary = load_dictionary("embedded://ipadic")
            .map_err(|error| format!("cannot load embedded IPADIC: {error}"))?;
        let segmenter = Segmenter::new(Mode::Normal, dictionary, None)
            .keep_whitespace(true)
            .max_grouping_len(Some(24));
        let identity = ProviderIdentity::new(
            "lindera-ipadic-file-fields",
            format!(
                "lindera-{}-{DICTIONARY_VERSION}-{READING_RULES_VERSION}-{}",
                lindera::get_version(),
                scores.version_suffix(),
            ),
            1,
        )
        .map_err(|error| format!("invalid reading provider identity: {error}"))?;
        Ok(Self {
            identity,
            scores,
            worker: Mutex::new(segmenter.into_worker()),
            cache: Mutex::new(StemCache::new(max_entries, max_payload_bytes)),
            parent_cache: Mutex::new(StemCache::new(
                if max_entries == 0 || max_payload_bytes == 0 {
                    0
                } else {
                    DEFAULT_PARENT_CACHE_ENTRIES
                },
                if max_entries == 0 || max_payload_bytes == 0 {
                    0
                } else {
                    DEFAULT_PARENT_CACHE_PAYLOAD_BYTES
                },
            )),
            selection: ReadingSelectionCounters::default(),
        })
    }

    #[allow(dead_code)] // The benchmark includes this module; the CLI only consumes representations.
    pub fn cache_diagnostics(&self) -> Result<StemCacheDiagnostics, String> {
        self.cache
            .lock()
            .map(|cache| cache.diagnostics)
            .map_err(|error| error.to_string())
    }

    #[allow(dead_code)] // Benchmarks inspect the parent-name parse cache separately.
    pub fn parent_cache_diagnostics(&self) -> Result<StemCacheDiagnostics, String> {
        self.parent_cache
            .lock()
            .map(|cache| cache.diagnostics)
            .map_err(|error| error.to_string())
    }

    pub fn selection_diagnostics(&self) -> ReadingSelectionDiagnostics {
        self.selection.snapshot()
    }

    fn analysis(&self, stem: &str, field: &str) -> Result<StemAnalysisView, RepresentationError> {
        let cache = if field == PARENT_FIELD {
            &self.parent_cache
        } else {
            &self.cache
        };
        let mut entries = cache
            .lock()
            .map_err(|error| provider_error(error.to_string()))?;
        if !entries.enabled() {
            drop(entries);
            return self.parse_stem(stem).map(StemAnalysisView::Owned);
        }
        if let Some((analysis, _)) = entries.entries.get(stem).cloned() {
            entries.diagnostics.hits += 1;
            return Ok(StemAnalysisView::Cached(analysis));
        }
        entries.diagnostics.misses += 1;
        drop(entries);
        let analysis = Arc::new(self.parse_stem(stem)?);
        cache
            .lock()
            .map_err(|error| provider_error(error.to_string()))?
            .insert(stem, Arc::clone(&analysis));
        Ok(StemAnalysisView::Cached(analysis))
    }

    fn parse_stem(&self, stem: &str) -> Result<StemAnalysis, RepresentationError> {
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
                return Ok(StemAnalysis {
                    pieces: Vec::new(),
                    mixed_roman: Vec::new(),
                });
            };
            if surface != token.surface.as_ref() {
                return Ok(StemAnalysis {
                    pieces: Vec::new(),
                    mixed_roman: Vec::new(),
                });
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
        let has_unknown_han = pieces
            .iter()
            .any(|piece| piece.has_han && piece.reading.is_none());
        let has_known_han = pieces
            .iter()
            .any(|piece| piece.has_han && piece.reading.is_some());
        let mixed_roman = if has_unknown_han && has_known_han {
            build_mixed_roman_templates(stem, &pieces)
        } else {
            Vec::new()
        };
        Ok(StemAnalysis {
            pieces,
            mixed_roman,
        })
    }
}

impl RepresentationProvider for JapaneseReadingProvider {
    fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    fn supports_field(&self, field: &kasane_engine::FieldId) -> bool {
        matches!(field.as_str(), STEM_FIELD | NAME_FIELD | PARENT_FIELD)
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let stem = candidate.text();
        let field = candidate.field_id().as_str();
        if !matches!(field, STEM_FIELD | NAME_FIELD | PARENT_FIELD)
            || stem.is_empty()
            || !contains_han(stem)
        {
            return Ok(Vec::new());
        }
        if stem.len() > MAX_STEM_BYTES {
            return self.representations_long(candidate);
        }
        self.representations_short(candidate, true, RepresentationLimits::default().max_origins)
    }
}

impl JapaneseReadingProvider {
    fn representations_short(
        &self,
        candidate: CandidateText<'_>,
        select: bool,
        max_full_origins: usize,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let stem = candidate.text();
        let field = candidate.field_id().as_str();

        let analysis_view = self.analysis(stem, field)?;
        let analysis = analysis_view.as_ref();
        let pieces = &analysis.pieces;

        let mut result = Vec::new();
        let mut full_text = String::new();
        let mut full_origins = Vec::with_capacity(pieces.len().min(max_full_origins));
        let mut covered = 0;
        let mut all_covered = true;
        let mut all_readable = true;
        let mut unknown_han = false;
        let mut known_han_tokens = 0;
        let mut full_origin_limit_hit = false;
        for piece in pieces {
            let source_range = &piece.source_range;
            if source_range.start != covered {
                all_covered = false;
                all_readable = false;
            }
            covered = source_range.end;
            let represented = match &piece.reading {
                Some(reading) if !reading.is_empty() => {
                    if piece.has_han {
                        known_han_tokens += 1;
                    }
                    reading.as_str()
                }
                _ if piece.has_han => {
                    all_readable = false;
                    unknown_han = true;
                    &stem[source_range.clone()]
                }
                _ => {
                    all_readable = false;
                    continue;
                }
            };
            if full_origins.len() >= max_full_origins {
                full_origin_limit_hit = true;
                all_covered = false;
                continue;
            }
            let representation_range = full_text.len()..full_text.len() + represented.len();
            full_text.push_str(represented);
            full_origins.push(OriginSpan::new(
                candidate.field_id().clone(),
                candidate.value_index(),
                source_range.clone(),
                representation_range,
            ));
        }
        if covered != stem.len() {
            all_covered = false;
            all_readable = false;
        }
        if full_origin_limit_hit {
            self.selection
                .span_heavy_paths_skipped
                .fetch_add(1, Ordering::Relaxed);
        }

        let full_path = if all_readable {
            Some((RepresentationKind::ReadingKana, self.scores.full_kana))
        } else if unknown_han {
            Some((RepresentationKind::ReadingMixed, self.scores.full_mixed))
        } else {
            None
        };
        if all_covered
            && known_han_tokens > 0
            && full_text != stem
            && let Some((kind, score)) = full_path
        {
            if select {
                full_text.shrink_to_fit();
            }
            let full = RepresentationInput::new(
                kind,
                full_text,
                full_origins,
                self.identity.clone(),
                Confidence::from_percent(score.confidence_percent)?,
                score.cost,
            );
            if full
                .validate(candidate, RepresentationLimits::default())
                .is_ok()
            {
                let full_index = result.len();
                result.push(full);
                if all_readable {
                    let spellings = romanize_standard_reading(result[full_index].text());
                    for spelling in &spellings {
                        let roman = RepresentationInput::new(
                            RepresentationKind::ReadingRomaji,
                            spelling.text(),
                            roman_origins(result[full_index].origins(), spelling.spans()),
                            self.identity.clone(),
                            Confidence::from_percent(self.scores.full_romaji.confidence_percent)?,
                            self.scores.full_romaji.cost,
                        );
                        if roman
                            .validate(candidate, RepresentationLimits::default())
                            .is_ok()
                        {
                            result.push(roman);
                        }
                    }
                    if field != STEM_FIELD && spellings.is_empty() {
                        let templates = build_mixed_roman_templates(stem, pieces);
                        append_mixed_roman_templates(
                            &mut result,
                            candidate,
                            pieces,
                            &templates,
                            &self.identity,
                            self.scores.mixed_romaji,
                        )?;
                    }
                } else if unknown_han {
                    append_mixed_roman_templates(
                        &mut result,
                        candidate,
                        pieces,
                        &analysis.mixed_roman,
                        &self.identity,
                        self.scores.mixed_romaji,
                    )?;
                }
            }
        }

        // Build all credible paths before selecting slots. Otherwise a useful
        // reading at the end of a dense name is lost solely by token order.
        let limit = if field == STEM_FIELD {
            MAX_REPRESENTATIONS
        } else {
            MAX_ADDITIONAL_FIELD_REPRESENTATIONS
        };
        for piece in pieces {
            if !piece.has_han {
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
                Confidence::from_percent(self.scores.token_kana.confidence_percent)?,
                self.scores.token_kana.cost,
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
            if full_origin_limit_hit {
                for spelling in romanize_standard_reading(reading) {
                    let roman = RepresentationInput::new(
                        RepresentationKind::ReadingRomaji,
                        spelling.text(),
                        vec![OriginSpan::new(
                            candidate.field_id().clone(),
                            candidate.value_index(),
                            source_range.clone(),
                            0..spelling.text().len(),
                        )],
                        self.identity.clone(),
                        Confidence::from_percent(self.scores.token_romaji.confidence_percent)?,
                        self.scores.token_romaji.cost,
                    );
                    if roman
                        .validate(candidate, RepresentationLimits::default())
                        .is_ok()
                        && !result.iter().any(|existing| {
                            existing.text() == roman.text() && existing.origins() == roman.origins()
                        })
                    {
                        result.push(roman);
                    }
                }
            }
        }
        if !select {
            return Ok(result);
        }
        // Short names have few paths. Keep the first occurrence without a hash table.
        let mut unique = 0;
        for i in 0..result.len() {
            if !result[..unique].contains(&result[i]) {
                result.swap(unique, i);
                unique += 1;
            }
        }
        result.truncate(unique);
        let (selected, omitted) = select_representations(result, limit, None);
        if omitted > 0 {
            self.selection
                .field_regions_limited
                .fetch_add(1, Ordering::Relaxed);
            self.selection
                .representations_omitted
                .fetch_add(omitted, Ordering::Relaxed);
        }
        Ok(selected)
    }

    fn representations_long(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        self.selection
            .long_field_values
            .fetch_add(1, Ordering::Relaxed);
        let stem = candidate.text();
        let windows = long_name_windows(stem);
        if windows.han_windows_omitted > 0 {
            self.selection
                .han_windows_omitted
                .fetch_add(windows.han_windows_omitted, Ordering::Relaxed);
        }
        if windows.oversize_graphemes_omitted > 0 {
            self.selection
                .oversize_graphemes_omitted
                .fetch_add(windows.oversize_graphemes_omitted, Ordering::Relaxed);
        }
        let mut ranges = windows.ranges;
        let token_tail = if let Some(last) = ranges.last() {
            self.tail_token_windows(candidate, last.clone())?
        } else {
            Vec::new()
        };
        let required_tail_start = if token_tail.is_empty() {
            (ranges.len() > 1).then(|| ranges.last().expect("at least two windows").start)
        } else {
            Some(token_tail[token_tail.len().saturating_sub(3)].start)
        };
        for range in token_tail {
            if !ranges.iter().any(|known| known.start == range.start) {
                ranges.push(range);
            }
        }
        ranges.sort_by_key(|range| range.start);
        let span_skips_before = self
            .selection
            .span_heavy_paths_skipped
            .load(Ordering::Relaxed);
        // Overlapping windows often yield the same reading at the same source
        // offsets. Validate each distinct input once, in encounter order.
        let mut by_start: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut representations = Vec::new();
        for range in ranges {
            let segment = &stem[range.clone()];
            let local = CandidateText::new(candidate.field_id(), candidate.value_index(), segment);
            for representation in
                self.representations_short(local, false, MAX_LONG_REPRESENTATION_ORIGINS)?
            {
                let origins = representation
                    .origins()
                    .iter()
                    .map(|origin| {
                        let source = origin.source_byte_range();
                        OriginSpan::new(
                            candidate.field_id().clone(),
                            candidate.value_index(),
                            (range.start + source.start)..(range.start + source.end),
                            origin.representation_byte_range().clone(),
                        )
                    })
                    .collect();
                let rebased = RepresentationInput::new(
                    representation.kind(),
                    representation.text(),
                    origins,
                    representation.provider().clone(),
                    representation.confidence(),
                    representation.cost(),
                );
                // Group indices only. Equal inputs must have the same first
                // offset, but readings at that offset can still differ.
                let start = rebased
                    .origins()
                    .first()
                    .map_or(0, |origin| origin.source_byte_range().start);
                let indices = by_start.entry(start).or_default();
                if !indices.iter().any(|&i| representations[i] == rebased) {
                    rebased.validate(candidate, RepresentationLimits::default())?;
                    indices.push(representations.len());
                    representations.push(rebased);
                }
            }
        }
        drop(by_start);
        let limit = if candidate.field_id().as_str() == STEM_FIELD {
            MAX_REPRESENTATIONS
        } else {
            MAX_ADDITIONAL_FIELD_REPRESENTATIONS
        };
        let (selected, omitted) =
            select_representations(representations, limit, required_tail_start);
        if omitted > 0
            || windows.han_windows_omitted > 0
            || self
                .selection
                .span_heavy_paths_skipped
                .load(Ordering::Relaxed)
                > span_skips_before
        {
            self.selection
                .field_regions_limited
                .fetch_add(1, Ordering::Relaxed);
            self.selection
                .representations_omitted
                .fetch_add(omitted, Ordering::Relaxed);
        }
        Ok(selected)
    }

    fn tail_token_windows(
        &self,
        candidate: CandidateText<'_>,
        last: Range<usize>,
    ) -> Result<Vec<Range<usize>>, RepresentationError> {
        let segment = &candidate.text()[last.clone()];
        let analysis = self.analysis(segment, candidate.field_id().as_str())?;
        let mut token_starts = analysis
            .as_ref()
            .pieces
            .iter()
            .rev()
            .filter(|piece| piece.has_han && piece.reading.is_some())
            .filter_map(|piece| {
                let start = piece.source_range.start;
                segment
                    .grapheme_indices(true)
                    .any(|(boundary, _)| boundary == start)
                    .then_some(last.start + start)
            })
            .take(MAX_LONG_NAME_TAIL_TOKEN_WINDOWS)
            .collect::<Vec<_>>();
        token_starts.reverse();
        Ok(token_starts
            .into_iter()
            .map(|start| start..last.end)
            .collect())
    }
}

struct LongNameWindows {
    ranges: Vec<Range<usize>>,
    han_windows_omitted: usize,
    oversize_graphemes_omitted: usize,
}

fn long_name_windows(stem: &str) -> LongNameWindows {
    let mut boundaries = Vec::new();
    let mut anchor_indices = vec![0];
    let mut omitted_han_graphemes = 0;
    let mut oversize_graphemes = 0;
    let mut prior_han = false;
    let mut last_han_anchor = 0;
    for (index, (byte, grapheme)) in stem.grapheme_indices(true).enumerate() {
        boundaries.push(byte);
        let han = contains_han(grapheme);
        if grapheme.len() > MAX_STEM_BYTES {
            oversize_graphemes += 1;
            if han {
                omitted_han_graphemes += 1;
            }
            prior_han = false;
            continue;
        }
        if han
            && (!prior_han || byte.saturating_sub(last_han_anchor) >= LONG_NAME_WINDOW_STRIDE_BYTES)
        {
            if index != 0 {
                anchor_indices.push(index);
            }
            last_han_anchor = byte;
        }
        prior_han = han;
    }
    boundaries.push(stem.len());
    if window_range_at(&boundaries, 0).is_none_or(|range| !contains_han(&stem[range])) {
        anchor_indices.remove(0);
    }
    let omitted = anchor_indices
        .len()
        .saturating_sub(MAX_LONG_NAME_HAN_WINDOWS);
    if omitted > 0 {
        let last = anchor_indices.len() - 1;
        anchor_indices = (0..MAX_LONG_NAME_HAN_WINDOWS)
            .map(|slot| anchor_indices[slot * last / (MAX_LONG_NAME_HAN_WINDOWS - 1)])
            .collect();
    }
    let ranges = anchor_indices
        .into_iter()
        .filter_map(|index| window_range_at(&boundaries, index))
        .collect();
    LongNameWindows {
        ranges,
        han_windows_omitted: omitted + omitted_han_graphemes,
        oversize_graphemes_omitted: oversize_graphemes,
    }
}

fn window_range_at(boundaries: &[usize], index: usize) -> Option<Range<usize>> {
    let start = *boundaries.get(index)?;
    let end_index = boundaries.partition_point(|byte| *byte <= start + MAX_STEM_BYTES) - 1;
    (end_index > index).then(|| start..boundaries[end_index])
}

// Callers pass distinct representations in first-seen order.
fn select_representations(
    mut unique: Vec<RepresentationInput>,
    limit: usize,
    required_tail_start: Option<usize>,
) -> (Vec<RepresentationInput>, usize) {
    if unique.len() <= limit {
        unique.shrink_to_fit();
        return (unique, 0);
    }
    let ranges = unique
        .iter()
        .map(|representation| {
            merged_source_ranges(
                representation
                    .origins()
                    .iter()
                    .map(|origin| origin.source_byte_range().clone())
                    .collect(),
            )
        })
        .collect::<Vec<_>>();
    let mut selected = vec![false; unique.len()];
    let mut count = 0;
    let mut covered = Vec::new();
    if let Some(tail_start) = required_tail_start
        && let Some(tail_index) = (0..unique.len())
            .filter(|index| {
                ranges[*index]
                    .first()
                    .is_some_and(|range| range.start >= tail_start)
            })
            .max_by_key(|index| {
                let source = &ranges[*index];
                (
                    search_value(unique[*index].kind()),
                    source.iter().map(Range::len).sum::<usize>(),
                    unique[*index].confidence().basis_points(),
                    source.last().map_or(0, |range| range.end),
                    std::cmp::Reverse(unique[*index].cost()),
                )
            })
    {
        selected[tail_index] = true;
        count += 1;
        covered.extend(ranges[tail_index].iter().cloned());
        covered = merged_source_ranges(covered);
    }
    while count < limit {
        let next = (0..unique.len())
            .filter(|index| !selected[*index])
            .max_by_key(|index| {
                let source = &ranges[*index];
                let newly_covered = source
                    .iter()
                    .map(|range| {
                        range.len()
                            - covered
                                .iter()
                                .map(|prior: &Range<usize>| {
                                    range
                                        .end
                                        .min(prior.end)
                                        .saturating_sub(range.start.max(prior.start))
                                })
                                .sum::<usize>()
                    })
                    .sum::<usize>();
                let total_coverage = source.iter().map(Range::len).sum::<usize>();
                let source_end = source.last().map_or(0, |range| range.end);
                (
                    newly_covered,
                    search_value(unique[*index].kind()),
                    total_coverage,
                    unique[*index].confidence().basis_points(),
                    source_end,
                    std::cmp::Reverse(unique[*index].cost()),
                    std::cmp::Reverse(*index),
                )
            });
        let Some(next) = next else {
            break;
        };
        selected[next] = true;
        count += 1;
        covered.extend(ranges[next].iter().cloned());
        covered = merged_source_ranges(covered);
    }
    let omitted = unique.len() - count;
    // Keep the returned allocation proportional to the small result limit.
    let mut result = Vec::with_capacity(count);
    for (representation, keep) in unique.into_iter().zip(selected) {
        if keep {
            result.push(representation);
        }
    }
    (result, omitted)
}

fn merged_source_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    ranges.dedup_by(|next, previous| {
        if next.start > previous.end {
            return false;
        }
        previous.end = previous.end.max(next.end);
        true
    });
    ranges
}

fn search_value(kind: RepresentationKind) -> u8 {
    match kind {
        RepresentationKind::ReadingRomaji => 4,
        RepresentationKind::ReadingMixedRomaji => 3,
        RepresentationKind::ReadingKana => 2,
        RepresentationKind::ReadingMixed => 1,
        _ => 0,
    }
}

fn append_mixed_roman_templates(
    result: &mut Vec<RepresentationInput>,
    candidate: CandidateText<'_>,
    pieces: &[StemPiece],
    templates: &[MixedRomanTemplate],
    identity: &ProviderIdentity,
    score: ReadingScore,
) -> Result<(), RepresentationError> {
    for template in templates {
        let origins = pieces
            .iter()
            .zip(&template.representation_ranges)
            .map(|(piece, range)| {
                OriginSpan::new(
                    candidate.field_id().clone(),
                    candidate.value_index(),
                    piece.source_range.clone(),
                    range.clone(),
                )
            })
            .collect();
        let roman = RepresentationInput::new(
            RepresentationKind::ReadingMixedRomaji,
            template.text.clone(),
            origins,
            identity.clone(),
            Confidence::from_percent(score.confidence_percent)?,
            score.cost,
        );
        if roman
            .validate(candidate, RepresentationLimits::default())
            .is_ok()
        {
            result.push(roman);
        }
    }
    Ok(())
}

fn build_mixed_roman_templates(stem: &str, pieces: &[StemPiece]) -> Vec<MixedRomanTemplate> {
    let roman_by_piece = pieces
        .iter()
        .map(|piece| {
            piece
                .reading
                .as_deref()
                .map(romanize_standard_reading)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    let mut result = Vec::with_capacity(2);
    for style in 0..2 {
        let mut text = String::new();
        let mut representation_ranges = Vec::with_capacity(pieces.len());
        let mut romanized_han = false;
        for (piece, spellings) in pieces.iter().zip(&roman_by_piece) {
            let source_range = piece.source_range.clone();
            let raw = piece
                .reading
                .as_deref()
                .unwrap_or(&stem[source_range.clone()]);
            let spelling = spellings.get(style).or_else(|| spellings.first());
            let represented = spelling.map_or(raw, |spelling| {
                romanized_han |= piece.has_han;
                spelling.text()
            });
            let range = text.len()..text.len() + represented.len();
            text.push_str(represented);
            representation_ranges.push(range);
        }
        if !romanized_han
            || result
                .iter()
                .any(|known: &MixedRomanTemplate| known.text == text)
        {
            continue;
        }
        result.push(MixedRomanTemplate {
            text,
            representation_ranges,
        });
    }
    result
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
        provider: "lindera-ipadic-file-fields".to_owned(),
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
    fn reading_score_profile_makes_uncalibrated_provider_weights_explicit() {
        let field = FieldId::new(STEM_FIELD);
        let candidate = CandidateText::new(&field, 0, "消化器内科");
        let default = JapaneseReadingProvider::new()
            .expect("default provider")
            .representations(candidate)
            .expect("default readings");
        let full = default
            .iter()
            .find(|representation| {
                representation.kind() == RepresentationKind::ReadingKana
                    && representation.text() == "しょうかきないか"
            })
            .expect("full kana reading");
        assert_eq!(full.confidence().basis_points(), 9_000);
        assert_eq!(full.cost(), 180);

        let flat =
            JapaneseReadingProvider::with_score_profile(ReadingScoreProfile::uniform(100, 0))
                .expect("flat provider")
                .representations(candidate)
                .expect("flat readings");
        assert!(
            flat.iter().all(|representation| {
                representation.confidence() == Confidence::CERTAIN && representation.cost() == 0
            }),
            "the sensitivity profile must control every emitted reading"
        );
    }

    #[test]
    fn reading_score_profile_rejects_invalid_confidence_at_construction() {
        let error =
            match JapaneseReadingProvider::with_score_profile(ReadingScoreProfile::uniform(101, 0))
            {
                Ok(_) => panic!("confidence above 100% must be rejected before candidate analysis"),
                Err(error) => error,
            };
        assert!(error.contains("confidence"), "unexpected error: {error}");
    }

    #[test]
    fn overlapping_windows_keep_the_first_seen_order_across_lookups() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(STEM_FIELD);
        let text = "大学資料設計-2026-検索".repeat(19);
        let item = CandidateText::new(&field, 7, &text);
        let first = provider.representations(item).expect("long reading");
        assert_eq!(first.len(), MAX_REPRESENTATIONS);
        for (i, reading) in first.iter().enumerate() {
            assert!(!first[..i].contains(reading));
            reading
                .validate(item, RepresentationLimits::default())
                .expect("rebased spans");
        }
        let omitted = provider.selection_diagnostics().representations_omitted;
        assert!(omitted > 0);
        let again = provider.representations(item).expect("cached analysis");
        assert_eq!(first, again);
        assert_eq!(
            provider.selection_diagnostics().representations_omitted,
            omitted * 2
        );
    }

    #[test]
    fn source_coverage_merges_touching_and_nested_ranges() {
        assert_eq!(
            merged_source_ranges(vec![12..16, 4..7, 0..2, 2..5, 4..6, 17..19, 11..16]),
            vec![0..7, 11..16, 17..19]
        );
    }

    #[test]
    fn long_name_keeps_a_readable_word_across_the_old_512_byte_boundary() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(STEM_FIELD);
        let stem = format!("{}今回", "x".repeat(510));
        assert!(stem.len() > MAX_STEM_BYTES);
        let candidate = CandidateText::new(&field, 0, &stem);
        let representations = provider.representations(candidate).expect("long reading");
        assert!(representations.iter().any(|representation| {
            representation.text().contains("こんかい")
                && representation
                    .origins()
                    .iter()
                    .any(|origin| origin.source_byte_range() == &(510..stem.len()))
        }));
        for representation in &representations {
            representation
                .validate(candidate, RepresentationLimits::default())
                .expect("original byte ranges");
        }
        assert_eq!(provider.selection_diagnostics().long_field_values, 1);
    }

    #[test]
    fn long_name_selection_preserves_a_tail_reading_under_three_name_slots() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(NAME_FIELD);
        let name = format!("今回{}消化器内科.txt", "x".repeat(520));
        let candidate = CandidateText::new(&field, 0, &name);
        let representations = provider
            .representations(candidate)
            .expect("long name reading");
        assert!(representations.len() <= MAX_ADDITIONAL_FIELD_REPRESENTATIONS);
        assert!(representations.iter().any(|representation| {
            representation.text().contains("konkai")
                && representation.origins().iter().any(|origin| {
                    origin.source_byte_range().start == 0
                        && origin.source_byte_range().end >= "今回".len()
                })
        }));
        let tail_start = "今回".len() + 520;
        assert!(representations.iter().any(|representation| {
            representation.text().contains("shoukakinaika")
                && representation.origins().iter().any(|origin| {
                    origin.source_byte_range().start <= tail_start
                        && origin.source_byte_range().end > tail_start
                })
        }));
        let diagnostics = provider.selection_diagnostics();
        assert_eq!(diagnostics.long_field_values, 1);
        assert!(diagnostics.field_regions_limited >= 1);
        assert!(diagnostics.representations_omitted >= 1);
    }

    #[test]
    fn many_han_regions_keep_the_last_window_and_report_the_window_budget() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(NAME_FIELD);
        let name = format!("今回{}消化器内科.txt", "今xxxxxxxxxxxxxxxxxxxx".repeat(40));
        let windows = long_name_windows(&name);
        assert_eq!(windows.ranges.len(), MAX_LONG_NAME_HAN_WINDOWS);
        assert!(windows.han_windows_omitted > 0);
        assert_eq!(
            windows.ranges.last().expect("last window").start,
            name.len() - "消化器内科.txt".len()
        );

        let candidate = CandidateText::new(&field, 0, &name);
        let representations = provider
            .representations(candidate)
            .expect("bounded reading");
        assert!(representations.iter().any(|representation| {
            representation.text() == "shoukakinaika.txt"
                && representation.origins().iter().any(|origin| {
                    origin.source_byte_range().start >= name.len() - "消化器内科.txt".len()
                })
        }));
        let diagnostics = provider.selection_diagnostics();
        assert!(diagnostics.han_windows_omitted > 0);
        assert!(diagnostics.field_regions_limited > 0);
    }

    #[test]
    fn oversized_grapheme_is_not_split_and_later_readings_remain_searchable() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(STEM_FIELD);
        let stem = format!("今{}今回", "\u{0301}".repeat(300));
        let windows = long_name_windows(&stem);
        assert_eq!(windows.oversize_graphemes_omitted, 1);
        assert_eq!(windows.han_windows_omitted, 1);
        assert_eq!(windows.ranges.len(), 1);
        assert_eq!(windows.ranges[0].start, stem.len() - "今回".len());

        let candidate = CandidateText::new(&field, 0, &stem);
        let representations = provider.representations(candidate).expect("later reading");
        assert!(representations.iter().any(|representation| {
            representation.text() == "konkai"
                && representation.origins().iter().any(|origin| {
                    origin.source_byte_range() == &(stem.len() - "今回".len()..stem.len())
                })
        }));
        assert_eq!(
            provider.selection_diagnostics().oversize_graphemes_omitted,
            1
        );
    }

    #[test]
    fn continuous_kanji_name_keeps_a_compound_suffix_and_extension() {
        let provider = JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = FieldId::new(NAME_FIELD);
        let name = format!("{}消化器内科.txt", "記".repeat(170));
        assert!(name.len() > MAX_STEM_BYTES);
        let representations = provider
            .representations(CandidateText::new(&field, 0, &name))
            .expect("long continuous name reading");
        assert!(
            representations
                .iter()
                .any(|representation| representation.text() == "shoukakinaika.txt")
        );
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

    #[test]
    fn unknown_han_between_known_words_keeps_a_searchable_ordered_mixed_path() {
        let stem = "今回𪚥内科";
        let representations = readings(stem);
        let mixed = representations
            .iter()
            .find(|representation| representation.kind() == RepresentationKind::ReadingMixed)
            .expect("known words around unknown han need an ordered path");
        assert_eq!(mixed.text(), "こんかい𪚥ないか");
        assert_eq!(mixed.origins().len(), 3);
        assert_eq!(mixed.origins()[0].source_byte_range(), &(0.."今回".len()));
        assert_eq!(
            mixed.origins()[1].source_byte_range(),
            &("今回".len().."今回𪚥".len())
        );
        assert_eq!(
            mixed.origins()[2].source_byte_range(),
            &("今回𪚥".len()..stem.len())
        );
        assert!(!representations.iter().any(|representation| {
            representation.kind() == RepresentationKind::ReadingKana
                && representation.text() == "こんかいないか"
        }));
        let mixed_key = representations
            .iter()
            .find(|representation| {
                representation.kind() == RepresentationKind::ReadingMixedRomaji
                    && representation.text() == "konkai𪚥naika"
            })
            .expect("IME key path must retain the unknown original span");
        assert_eq!(mixed_key.origins().len(), 3);
        assert_eq!(
            mixed_key.origins()[1].source_byte_range(),
            &("今回".len().."今回𪚥".len())
        );

        let field = FieldId::new(STEM_FIELD);
        let cached = JapaneseReadingProvider::with_cache_limits(2, 16_384)
            .expect("cached embedded dictionary");
        cached
            .representations(CandidateText::new(&field, 0, stem))
            .expect("populate mixed template cache");
        let reused = cached
            .representations(CandidateText::new(&field, 1, stem))
            .expect("reuse mixed template with a new value index");
        let uncached = JapaneseReadingProvider::with_cache_limits(0, 0)
            .expect("uncached embedded dictionary")
            .representations(CandidateText::new(&field, 1, stem))
            .expect("uncached mixed path");
        let paths = |items: &[RepresentationInput]| {
            items
                .iter()
                .filter(|item| item.kind() == RepresentationKind::ReadingMixedRomaji)
                .map(|item| {
                    (
                        item.text().to_owned(),
                        item.origins()
                            .iter()
                            .map(|origin| {
                                assert_eq!(origin.value_index(), 1);
                                (
                                    origin.source_byte_range().clone(),
                                    origin.representation_byte_range().clone(),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&reused), paths(&uncached));
    }

    #[test]
    fn file_name_keeps_extension_literal_and_parent_analysis_is_shared() {
        let provider = JapaneseReadingProvider::new().expect("embedded dictionary");
        let name_field = FieldId::new(NAME_FIELD);
        let name = "今回.txt";
        let name_paths = provider
            .representations(CandidateText::new(&name_field, 0, name))
            .expect("file name reading");
        let keyed = name_paths
            .iter()
            .find(|path| {
                path.kind() == RepresentationKind::ReadingMixedRomaji && path.text() == "konkai.txt"
            })
            .expect("known reading must retain the exact extension");
        assert_eq!(keyed.origins()[0].source_byte_range(), &(0.."今回".len()));
        assert_eq!(
            keyed.origins().last().unwrap().source_byte_range().end,
            name.len()
        );
        assert!(keyed.origins().windows(2).all(|pair| {
            pair[0].source_byte_range().end == pair[1].source_byte_range().start
                && pair[0].representation_byte_range().end
                    == pair[1].representation_byte_range().start
        }));
        assert!(!name_paths.iter().any(|path| path.text() == "konkai.md"));

        let parent_field = FieldId::new(PARENT_FIELD);
        let parent = "消化器内科";
        let first = provider
            .representations(CandidateText::new(&parent_field, 0, parent))
            .expect("first parent reading");
        let second = provider
            .representations(CandidateText::new(&parent_field, 1, parent))
            .expect("shared parent reading");
        let stats = provider
            .parent_cache_diagnostics()
            .expect("parent cache stats");
        assert_eq!((stats.misses, stats.hits, stats.entries), (1, 1, 1));
        assert!(first.iter().any(|path| path.text() == "shoukakinaika"));
        assert!(second.iter().all(|path| {
            path.origins()
                .iter()
                .all(|origin| origin.value_index() == 1)
        }));
        assert!(first.len() <= MAX_ADDITIONAL_FIELD_REPRESENTATIONS);
        assert!(second.len() <= MAX_ADDITIONAL_FIELD_REPRESENTATIONS);
    }
}
