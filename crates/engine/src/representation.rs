use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use thiserror::Error;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use crate::model::{FieldId, ItemId};

/// Maximum confidence value, expressed in basis points.
pub const MAX_CONFIDENCE_BASIS_POINTS: u16 = 10_000;
/// Generated readings are hypotheses and may not claim majority confidence.
pub const MAX_GENERATED_READING_CONFIDENCE_BASIS_POINTS: u16 = 5_000;

/// Stable identity of the component that produced a representation.
///
/// `generation` changes whenever a provider's dictionary, rules, or settings
/// change. Keeping it with every representation prevents snapshots from
/// silently mixing results produced by different provider states.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderIdentity {
    name: Arc<str>,
    version: Arc<str>,
    generation: u64,
}

impl ProviderIdentity {
    pub fn new(
        name: impl Into<Arc<str>>,
        version: impl Into<Arc<str>>,
        generation: u64,
    ) -> Result<Self, RepresentationError> {
        let name = name.into();
        let version = version.into();
        validate_identity_part("name", &name)?;
        validate_identity_part("version", &version)?;
        Ok(Self {
            name,
            version,
            generation,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

fn validate_identity_part(part: &'static str, value: &str) -> Result<(), RepresentationError> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(RepresentationError::InvalidProviderIdentity { part });
    }
    Ok(())
}

/// Kind of searchable text derived from an item's original field value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum RepresentationKind {
    /// A kana reading such as `しょうかきないか`.
    ReadingKana,
    /// A romaji reading or IME key sequence such as `shoukakinaika`.
    ReadingRomaji,
    /// A partial kana reading with unknown spans kept verbatim, such as
    /// `こんかい𪚥ないか`. It must not claim a complete pronunciation.
    ReadingMixed,
    /// An IME key path for the known parts of a mixed reading, with unknown
    /// spans still literal, such as `konkai𪚥naika`.
    ReadingMixedRomaji,
    /// A model-proposed kana reading for an otherwise unknown source span.
    /// Registration requires low confidence and a monotonic origin alignment.
    GeneratedReadingKana,
    /// A model-proposed romaji reading or key sequence. It is kept separate
    /// from verified readings and does not receive their exact-match tier.
    GeneratedReadingRomaji,
    /// A curated alternate name which is not a character-for-character reading.
    Alias,
    /// A provider-produced key sequence distinct from a conventional reading.
    Typing,
}

/// Provider confidence stored without floating-point comparison ambiguity.
///
/// Values use basis points: `10_000` means 100%, `9_500` means 95%.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Confidence(u16);

impl Confidence {
    pub const CERTAIN: Self = Self(MAX_CONFIDENCE_BASIS_POINTS);

    pub fn from_basis_points(basis_points: u16) -> Result<Self, RepresentationError> {
        if basis_points > MAX_CONFIDENCE_BASIS_POINTS {
            return Err(RepresentationError::InvalidConfidence { basis_points });
        }
        Ok(Self(basis_points))
    }

    pub fn from_percent(percent: u8) -> Result<Self, RepresentationError> {
        Self::from_basis_points(u16::from(percent).saturating_mul(100))
    }

    #[must_use]
    pub const fn basis_points(self) -> u16 {
        self.0
    }

    pub(crate) fn ranking_penalty(self) -> u32 {
        u32::from(MAX_CONFIDENCE_BASIS_POINTS - self.0).div_ceil(1_000)
    }
}

/// A mapping from a byte range in derived text back to its original value.
///
/// Several spans may overlap on either side. This supports mappings such as a
/// whole-word reading where a single kana cannot be attributed honestly to one
/// particular kanji. All ranges are UTF-8 byte ranges and are validated before
/// a representation is accepted. Source and representation ranges must also
/// end on extended grapheme boundaries for safe original-text highlighting.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OriginSpan {
    field_id: FieldId,
    value_index: usize,
    source_byte_range: Range<usize>,
    representation_byte_range: Range<usize>,
}

impl OriginSpan {
    #[must_use]
    pub fn new(
        field_id: FieldId,
        value_index: usize,
        source_byte_range: Range<usize>,
        representation_byte_range: Range<usize>,
    ) -> Self {
        Self {
            field_id,
            value_index,
            source_byte_range,
            representation_byte_range,
        }
    }

    #[must_use]
    pub fn field_id(&self) -> &FieldId {
        &self.field_id
    }

    #[must_use]
    pub const fn value_index(&self) -> usize {
        self.value_index
    }

    #[must_use]
    pub const fn source_byte_range(&self) -> &Range<usize> {
        &self.source_byte_range
    }

    #[must_use]
    pub const fn representation_byte_range(&self) -> &Range<usize> {
        &self.representation_byte_range
    }
}

/// One derived candidate representation ready to be registered on an item.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepresentationInput {
    kind: RepresentationKind,
    text: String,
    origins: Vec<OriginSpan>,
    provider: ProviderIdentity,
    confidence: Confidence,
    cost: u32,
}

impl RepresentationInput {
    #[must_use]
    pub fn new(
        kind: RepresentationKind,
        text: impl Into<String>,
        origins: Vec<OriginSpan>,
        provider: ProviderIdentity,
        confidence: Confidence,
        cost: u32,
    ) -> Self {
        Self {
            kind,
            text: text.into(),
            origins,
            provider,
            confidence,
            cost,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> RepresentationKind {
        self.kind
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn origins(&self) -> &[OriginSpan] {
        &self.origins
    }

    #[must_use]
    pub const fn provider(&self) -> &ProviderIdentity {
        &self.provider
    }

    #[must_use]
    pub const fn confidence(&self) -> Confidence {
        self.confidence
    }

    #[must_use]
    pub const fn cost(&self) -> u32 {
        self.cost
    }

    /// Validate text, provenance ranges, confidence, and cost against a source
    /// field value before registering this representation.
    pub fn validate(
        &self,
        candidate: CandidateText<'_>,
        limits: RepresentationLimits,
    ) -> Result<(), RepresentationError> {
        validate_representation(self, candidate, limits)
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        RepresentationKind,
        String,
        Vec<OriginSpan>,
        ProviderIdentity,
        Confidence,
        u32,
    ) {
        (
            self.kind,
            self.text,
            self.origins,
            self.provider,
            self.confidence,
            self.cost,
        )
    }
}

/// Original candidate field value supplied to a representation provider.
#[derive(Debug, Clone, Copy)]
pub struct CandidateText<'a> {
    item_id: Option<&'a ItemId>,
    field_id: &'a FieldId,
    value_index: usize,
    text: &'a str,
}

impl<'a> CandidateText<'a> {
    #[must_use]
    pub const fn new(field_id: &'a FieldId, value_index: usize, text: &'a str) -> Self {
        Self {
            item_id: None,
            field_id,
            value_index,
            text,
        }
    }

    #[must_use]
    pub const fn for_item(
        item_id: &'a ItemId,
        field_id: &'a FieldId,
        value_index: usize,
        text: &'a str,
    ) -> Self {
        Self {
            item_id: Some(item_id),
            field_id,
            value_index,
            text,
        }
    }

    #[must_use]
    pub const fn item_id(self) -> Option<&'a ItemId> {
        self.item_id
    }

    #[must_use]
    pub const fn field_id(self) -> &'a FieldId {
        self.field_id
    }

    #[must_use]
    pub const fn value_index(self) -> usize {
        self.value_index
    }

    #[must_use]
    pub const fn text(self) -> &'a str {
        self.text
    }
}

/// Resource limits for representation registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepresentationLimits {
    pub max_text_bytes: usize,
    pub max_origins: usize,
    pub max_cost: u32,
}

impl Default for RepresentationLimits {
    fn default() -> Self {
        Self {
            max_text_bytes: 1_048_576,
            max_origins: 1_024,
            max_cost: 1_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RepresentationError {
    #[error("provider {part} must be non-empty and contain no control characters")]
    InvalidProviderIdentity { part: &'static str },
    #[error("confidence {basis_points} basis points is greater than 10000")]
    InvalidConfidence { basis_points: u16 },
    #[error(
        "generated-reading confidence {actual} basis points exceeds the {limit} basis-point limit"
    )]
    GeneratedReadingConfidenceTooHigh { actual: u16, limit: u16 },
    #[error("derived representation must not be empty")]
    EmptyText,
    #[error("derived representation has {actual} bytes; limit is {limit}")]
    TextTooLong { actual: usize, limit: usize },
    #[error("derived representation has no provenance spans")]
    MissingOrigins,
    #[error("derived representation has {actual} provenance spans; limit is {limit}")]
    TooManyOrigins { actual: usize, limit: usize },
    #[error("representation cost {actual} exceeds limit {limit}")]
    CostTooHigh { actual: u32, limit: u32 },
    #[error("origin span {index} targets field {actual}, expected {expected}")]
    WrongField {
        index: usize,
        actual: FieldId,
        expected: FieldId,
    },
    #[error("origin span {index} targets value {actual}, expected {expected}")]
    WrongValue {
        index: usize,
        actual: usize,
        expected: usize,
    },
    #[error("origin span {index} has invalid source byte range {range:?}")]
    InvalidSourceRange { index: usize, range: Range<usize> },
    #[error("origin span {index} has invalid representation byte range {range:?}")]
    InvalidRepresentationRange { index: usize, range: Range<usize> },
    #[error("provenance spans do not cover derived representation byte {byte}")]
    UnmappedRepresentationByte { byte: usize },
    #[error("generated reading has no monotonic origin path covering its derived text")]
    GeneratedReadingAlignmentMissing,
    #[error("manual representation was produced by {actual:?}, expected {expected:?}")]
    WrongProvider {
        actual: ProviderIdentity,
        expected: ProviderIdentity,
    },
    #[error("representation provider {provider} failed: {message}")]
    ProviderFailure { provider: String, message: String },
}

/// Validate a representation without registering it.
pub fn validate_representation(
    representation: &RepresentationInput,
    candidate: CandidateText<'_>,
    limits: RepresentationLimits,
) -> Result<(), RepresentationError> {
    if representation.text.is_empty() {
        return Err(RepresentationError::EmptyText);
    }
    if representation.text.len() > limits.max_text_bytes {
        return Err(RepresentationError::TextTooLong {
            actual: representation.text.len(),
            limit: limits.max_text_bytes,
        });
    }
    if representation.origins.is_empty() {
        return Err(RepresentationError::MissingOrigins);
    }
    if representation.origins.len() > limits.max_origins {
        return Err(RepresentationError::TooManyOrigins {
            actual: representation.origins.len(),
            limit: limits.max_origins,
        });
    }
    if representation.cost > limits.max_cost {
        return Err(RepresentationError::CostTooHigh {
            actual: representation.cost,
            limit: limits.max_cost,
        });
    }

    let spans = representation.origins.len();
    let source_boundaries = GraphemeBoundaries::new(candidate.text, spans);
    let representation_boundaries = GraphemeBoundaries::new(&representation.text, spans);
    let mut represented = vec![false; representation.text.len()];
    for (index, origin) in representation.origins.iter().enumerate() {
        if origin.field_id != *candidate.field_id {
            return Err(RepresentationError::WrongField {
                index,
                actual: origin.field_id.clone(),
                expected: candidate.field_id.clone(),
            });
        }
        if origin.value_index != candidate.value_index {
            return Err(RepresentationError::WrongValue {
                index,
                actual: origin.value_index,
                expected: candidate.value_index,
            });
        }
        if !source_boundaries.valid_nonempty_range(&origin.source_byte_range) {
            return Err(RepresentationError::InvalidSourceRange {
                index,
                range: origin.source_byte_range.clone(),
            });
        }
        if !representation_boundaries.valid_nonempty_range(&origin.representation_byte_range) {
            return Err(RepresentationError::InvalidRepresentationRange {
                index,
                range: origin.representation_byte_range.clone(),
            });
        }
        represented[origin.representation_byte_range.clone()].fill(true);
    }

    if let Some(byte) = represented.iter().position(|mapped| !mapped) {
        return Err(RepresentationError::UnmappedRepresentationByte { byte });
    }
    if is_generated_reading(representation.kind) {
        let confidence = representation.confidence.basis_points();
        if confidence > MAX_GENERATED_READING_CONFIDENCE_BASIS_POINTS {
            return Err(RepresentationError::GeneratedReadingConfidenceTooHigh {
                actual: confidence,
                limit: MAX_GENERATED_READING_CONFIDENCE_BASIS_POINTS,
            });
        }
        if !has_monotonic_generated_alignment(&representation.origins, representation.text.len()) {
            return Err(RepresentationError::GeneratedReadingAlignmentMissing);
        }
    }
    Ok(())
}

fn is_generated_reading(kind: RepresentationKind) -> bool {
    matches!(
        kind,
        RepresentationKind::GeneratedReadingKana | RepresentationKind::GeneratedReadingRomaji
    )
}

fn has_monotonic_generated_alignment(origins: &[OriginSpan], derived_len: usize) -> bool {
    let mut ordered = origins.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|origin| {
        (
            origin.representation_byte_range.end,
            origin.representation_byte_range.start,
            origin.source_byte_range.end,
            origin.source_byte_range.start,
        )
    });
    let mut reachable = vec![false; ordered.len()];
    for (index, origin) in ordered.iter().enumerate() {
        reachable[index] = origin.representation_byte_range.start == 0
            || ordered[..index]
                .iter()
                .zip(&reachable[..index])
                .any(|(previous, reachable)| {
                    *reachable
                        && previous.representation_byte_range.end
                            >= origin.representation_byte_range.start
                        && previous.representation_byte_range.end
                            < origin.representation_byte_range.end
                        && previous.source_byte_range.end == origin.source_byte_range.start
                });
        if reachable[index] && origin.representation_byte_range.end == derived_len {
            return true;
        }
    }
    false
}

// A token often refers to a single span in a much longer name. Probe its
// endpoints directly. With many spans, scan once instead so overlapping ranges
// cannot repeatedly walk the same regional-indicator or combining sequence.
struct GraphemeBoundaries<'a> {
    text: &'a str,
    starts: Option<Vec<u64>>,
}

impl<'a> GraphemeBoundaries<'a> {
    fn new(text: &'a str, spans: usize) -> Self {
        let starts = (spans > 4).then(|| {
            // One bit per byte, independent of the number of overlapping spans.
            let mut starts = vec![0u64; text.len().div_ceil(64)];
            for (offset, _) in text.grapheme_indices(true) {
                starts[offset / 64] |= 1 << (offset % 64);
            }
            starts
        });
        Self { text, starts }
    }

    fn contains(&self, offset: usize) -> bool {
        if offset == 0 || offset == self.text.len() {
            return true;
        }
        if let Some(starts) = &self.starts {
            return starts
                .get(offset / 64)
                .is_some_and(|word| word & (1 << (offset % 64)) != 0);
        }
        self.text.is_char_boundary(offset)
            && GraphemeCursor::new(offset, self.text.len(), true)
                .is_boundary(self.text, 0)
                .expect("the complete string is available at a UTF-8 boundary")
    }

    fn valid_nonempty_range(&self, range: &Range<usize>) -> bool {
        range.start < range.end
            && range.end <= self.text.len()
            && self.contains(range.start)
            && self.contains(range.end)
    }
}

/// Pluggable source of candidate-side readings and aliases.
///
/// Implementations may wrap a user dictionary, a morphological analyzer, or a
/// domain service. The search engine only consumes validated representations;
/// provider lifecycle and I/O remain outside the search worker.
pub trait RepresentationProvider: Send + Sync + 'static {
    fn identity(&self) -> &ProviderIdentity;

    /// Returns whether this provider can derive representations for a field.
    /// The default preserves providers that accept arbitrary application fields.
    fn supports_field(&self, _field: &FieldId) -> bool {
        true
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError>;
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ManualKey {
    item_id: Option<ItemId>,
    field_id: FieldId,
    value_index: usize,
    source_text: String,
}

/// Deterministic provider for explicit user or test-supplied representations.
///
/// Entries are keyed by the complete original field value as well as field and
/// value index, so a representation cannot leak to another candidate merely
/// because its field layout is the same.
#[derive(Debug, Clone)]
pub struct ManualRepresentationProvider {
    identity: ProviderIdentity,
    limits: RepresentationLimits,
    entries: BTreeMap<ManualKey, Vec<RepresentationInput>>,
}

impl ManualRepresentationProvider {
    #[must_use]
    pub fn new(identity: ProviderIdentity) -> Self {
        Self {
            identity,
            limits: RepresentationLimits::default(),
            entries: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn limits(mut self, limits: RepresentationLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Register an already constructed representation for one exact source
    /// field value.
    pub fn insert(
        &mut self,
        source_text: impl Into<String>,
        representation: RepresentationInput,
    ) -> Result<(), RepresentationError> {
        if representation.provider != self.identity {
            return Err(RepresentationError::WrongProvider {
                actual: representation.provider.clone(),
                expected: self.identity.clone(),
            });
        }
        let Some(origin) = representation.origins.first() else {
            return Err(RepresentationError::MissingOrigins);
        };
        let source_text = source_text.into();
        let key = ManualKey {
            item_id: None,
            field_id: origin.field_id.clone(),
            value_index: origin.value_index,
            source_text,
        };
        let candidate = CandidateText::new(&key.field_id, key.value_index, &key.source_text);
        representation.validate(candidate, self.limits)?;
        self.entries.entry(key).or_default().push(representation);
        Ok(())
    }

    /// Register a representation for only one item identity. Unlike a global
    /// field-value mapping, this preserves individual user-defined aliases on
    /// identically named candidates.
    pub fn insert_for_item(
        &mut self,
        item_id: ItemId,
        source_text: impl Into<String>,
        representation: RepresentationInput,
    ) -> Result<(), RepresentationError> {
        if representation.provider != self.identity {
            return Err(RepresentationError::WrongProvider {
                actual: representation.provider.clone(),
                expected: self.identity.clone(),
            });
        }
        let Some(origin) = representation.origins.first() else {
            return Err(RepresentationError::MissingOrigins);
        };
        let source_text = source_text.into();
        let key = ManualKey {
            item_id: Some(item_id),
            field_id: origin.field_id.clone(),
            value_index: origin.value_index,
            source_text,
        };
        let candidate = CandidateText::new(&key.field_id, key.value_index, &key.source_text);
        representation.validate(candidate, self.limits)?;
        self.entries.entry(key).or_default().push(representation);
        Ok(())
    }

    /// Register a representation whose complete derived text maps to one range
    /// of the original value.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_full_mapping(
        &mut self,
        field_id: FieldId,
        value_index: usize,
        source_text: impl Into<String>,
        source_byte_range: Range<usize>,
        kind: RepresentationKind,
        representation_text: impl Into<String>,
        confidence: Confidence,
        cost: u32,
    ) -> Result<(), RepresentationError> {
        let representation_text = representation_text.into();
        let origin = OriginSpan::new(
            field_id,
            value_index,
            source_byte_range,
            0..representation_text.len(),
        );
        let representation = RepresentationInput::new(
            kind,
            representation_text,
            vec![origin],
            self.identity.clone(),
            confidence,
            cost,
        );
        self.insert(source_text, representation)
    }

    /// Register a full-range mapping for one item identity. This is the
    /// convenient form for curated aliases: identically named items do not
    /// inherit one another's aliases.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_full_mapping_for_item(
        &mut self,
        item_id: ItemId,
        field_id: FieldId,
        value_index: usize,
        source_text: impl Into<String>,
        source_byte_range: Range<usize>,
        kind: RepresentationKind,
        representation_text: impl Into<String>,
        confidence: Confidence,
        cost: u32,
    ) -> Result<(), RepresentationError> {
        let representation_text = representation_text.into();
        let origin = OriginSpan::new(
            field_id,
            value_index,
            source_byte_range,
            0..representation_text.len(),
        );
        let representation = RepresentationInput::new(
            kind,
            representation_text,
            vec![origin],
            self.identity.clone(),
            confidence,
            cost,
        );
        self.insert_for_item(item_id, source_text, representation)
    }
}

impl RepresentationProvider for ManualRepresentationProvider {
    fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let key = ManualKey {
            item_id: None,
            field_id: candidate.field_id.clone(),
            value_index: candidate.value_index,
            source_text: candidate.text.to_owned(),
        };
        let mut representations = self.entries.get(&key).cloned().unwrap_or_default();
        if let Some(item_id) = candidate.item_id {
            let specific = ManualKey {
                item_id: Some(item_id.clone()),
                ..key
            };
            if let Some(entries) = self.entries.get(&specific) {
                representations.extend(entries.iter().cloned());
            }
        }
        Ok(representations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ProviderIdentity {
        ProviderIdentity::new("manual", "fixture-1", 7).expect("valid provider")
    }

    #[test]
    fn confidence_rejects_values_above_one_hundred_percent() {
        assert_eq!(
            Confidence::from_basis_points(10_001),
            Err(RepresentationError::InvalidConfidence {
                basis_points: 10_001
            })
        );
        assert_eq!(
            Confidence::from_percent(95)
                .expect("valid confidence")
                .basis_points(),
            9_500
        );
    }

    #[test]
    fn generated_reading_requires_low_confidence_and_a_monotonic_alignment() {
        let field = FieldId::new("stem");
        let source = "未知語";
        let high_confidence = RepresentationInput::new(
            RepresentationKind::GeneratedReadingKana,
            "みちご",
            vec![OriginSpan::new(
                field.clone(),
                0,
                0..source.len(),
                0.."みちご".len(),
            )],
            provider(),
            Confidence::from_percent(51).expect("valid general confidence"),
            20,
        );
        assert_eq!(
            high_confidence.validate(
                CandidateText::new(&field, 0, source),
                RepresentationLimits::default()
            ),
            Err(RepresentationError::GeneratedReadingConfidenceTooHigh {
                actual: 5_100,
                limit: MAX_GENERATED_READING_CONFIDENCE_BASIS_POINTS,
            })
        );

        let crossing = RepresentationInput::new(
            RepresentationKind::GeneratedReadingKana,
            "みちご",
            vec![
                OriginSpan::new(field.clone(), 0, 3..6, 0..3),
                OriginSpan::new(field.clone(), 0, 0..3, 3.."みちご".len()),
            ],
            provider(),
            Confidence::from_percent(40).expect("confidence"),
            20,
        );
        assert_eq!(
            crossing.validate(
                CandidateText::new(&field, 0, source),
                RepresentationLimits::default()
            ),
            Err(RepresentationError::GeneratedReadingAlignmentMissing)
        );

        let aligned = RepresentationInput::new(
            RepresentationKind::GeneratedReadingKana,
            "みちご",
            vec![OriginSpan::new(
                field.clone(),
                0,
                0..source.len(),
                0.."みちご".len(),
            )],
            provider(),
            Confidence::from_percent(40).expect("confidence"),
            20,
        );
        assert_eq!(
            aligned.validate(
                CandidateText::new(&field, 0, source),
                RepresentationLimits::default()
            ),
            Ok(())
        );
    }

    #[test]
    fn validation_accepts_whole_word_reading_with_utf8_ranges() {
        let field = FieldId::new("stem");
        let source = "消化器内科";
        let derived = "shoukakinaika";
        let representation = RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            derived,
            vec![OriginSpan::new(
                field.clone(),
                0,
                0..source.len(),
                0..derived.len(),
            )],
            provider(),
            Confidence::CERTAIN,
            4,
        );

        assert_eq!(
            representation.validate(
                CandidateText::new(&field, 0, source),
                RepresentationLimits::default()
            ),
            Ok(())
        );
    }

    #[test]
    fn validation_rejects_ranges_that_split_utf8_characters() {
        let field = FieldId::new("name");
        let representation = RepresentationInput::new(
            RepresentationKind::ReadingKana,
            "たみっち",
            vec![OriginSpan::new(field.clone(), 0, 1..6, 0..12)],
            provider(),
            Confidence::CERTAIN,
            0,
        );

        assert!(matches!(
            representation.validate(
                CandidateText::new(&field, 0, "田道"),
                RepresentationLimits::default()
            ),
            Err(RepresentationError::InvalidSourceRange { index: 0, .. })
        ));
    }

    #[test]
    fn boundary_probes_and_index_agree_with_extended_graphemes() {
        for text in [
            "",
            "name\r\nnext",
            &format!("{}a\u{301}{}", "x".repeat(63), "男".repeat(26)),
            "a\u{301}か\u{3099}字",
            "👨🏽\u{200d}👩\u{200d}👧",
            "🇯🇵🇫🇷🇬",
            "क्\u{200d}ष",
            "\u{1100}\u{1161}\u{11a8}",
        ] {
            let expected = text
                .grapheme_indices(true)
                .map(|(byte, _)| byte)
                .chain([text.len()])
                .collect::<Vec<_>>();
            for spans in [1, 4, 5, 64] {
                let boundaries = GraphemeBoundaries::new(text, spans);
                for offset in 0..=text.len() + 1 {
                    assert_eq!(
                        boundaries.contains(offset),
                        expected.contains(&offset),
                        "{text:?} at {offset} with {spans} spans"
                    );
                }
                for pair in expected.windows(2) {
                    assert!(boundaries.valid_nonempty_range(&(pair[0]..pair[1])));
                }
                assert!(!boundaries.valid_nonempty_range(&(0..0)));
                assert!(!boundaries.valid_nonempty_range(&(0..usize::MAX)));
            }
        }
    }

    #[test]
    fn validation_rejects_ranges_that_split_extended_graphemes() {
        let field = FieldId::new("name");
        let original = "e\u{301}mail";
        let representation = RepresentationInput::new(
            RepresentationKind::Alias,
            "mail",
            vec![OriginSpan::new(field.clone(), 0, 0..1, 0..4)],
            provider(),
            Confidence::CERTAIN,
            0,
        );

        assert!(matches!(
            representation.validate(
                CandidateText::new(&field, 0, original),
                RepresentationLimits::default()
            ),
            Err(RepresentationError::InvalidSourceRange { index: 0, .. })
        ));
    }

    #[test]
    fn validation_requires_every_derived_byte_to_have_provenance() {
        let field = FieldId::new("stem");
        let representation = RepresentationInput::new(
            RepresentationKind::Alias,
            "digestive",
            vec![OriginSpan::new(field.clone(), 0, 0..9, 0..6)],
            provider(),
            Confidence::from_percent(80).expect("valid confidence"),
            20,
        );

        assert_eq!(
            representation.validate(
                CandidateText::new(&field, 0, "消化器"),
                RepresentationLimits::default()
            ),
            Err(RepresentationError::UnmappedRepresentationByte { byte: 6 })
        );
    }

    #[test]
    fn manual_provider_matches_the_complete_original_value() {
        let identity = provider();
        let field = FieldId::new("stem");
        let source = "消化器内科";
        let mut provider = ManualRepresentationProvider::new(identity);
        provider
            .insert_full_mapping(
                field.clone(),
                0,
                source,
                0..source.len(),
                RepresentationKind::ReadingRomaji,
                "shoukakinaika",
                Confidence::CERTAIN,
                0,
            )
            .expect("valid manual representation");

        assert_eq!(
            provider
                .representations(CandidateText::new(&field, 0, source))
                .expect("provider succeeds")
                .len(),
            1
        );
        assert!(
            provider
                .representations(CandidateText::new(&field, 0, "消火器内科"))
                .expect("provider succeeds")
                .is_empty()
        );
    }

    #[test]
    fn manual_provider_rejects_a_different_provider_generation() {
        let field = FieldId::new("stem");
        let source = "消化器内科";
        let other = ProviderIdentity::new("manual", "fixture-1", 8).expect("valid provider");
        let representation = RepresentationInput::new(
            RepresentationKind::ReadingKana,
            "しょうかきないか",
            vec![OriginSpan::new(field, 0, 0..source.len(), 0..24)],
            other,
            Confidence::CERTAIN,
            0,
        );
        let mut provider = ManualRepresentationProvider::new(provider());

        assert!(matches!(
            provider.insert(source, representation),
            Err(RepresentationError::WrongProvider { .. })
        ));
    }

    #[test]
    fn item_specific_alias_does_not_leak_between_identically_named_candidates() {
        let field = FieldId::new("stem");
        let source = "同名";
        let first = ItemId::new(crate::model::SourceId::new("test"), "first");
        let second = ItemId::new(crate::model::SourceId::new("test"), "second");
        let mut manual = ManualRepresentationProvider::new(provider());
        manual
            .insert_full_mapping_for_item(
                first.clone(),
                field.clone(),
                0,
                source,
                0..source.len(),
                RepresentationKind::Alias,
                "my-favorite",
                Confidence::CERTAIN,
                0,
            )
            .expect("valid item alias");

        assert_eq!(
            manual
                .representations(CandidateText::for_item(&first, &field, 0, source))
                .expect("provider succeeds")
                .len(),
            1
        );
        assert!(
            manual
                .representations(CandidateText::for_item(&second, &field, 0, source))
                .expect("provider succeeds")
                .is_empty()
        );
    }
}
