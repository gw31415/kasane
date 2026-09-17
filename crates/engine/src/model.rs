use std::ffi::{OsStr, OsString};
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use crate::query::QueryLimits;
use crate::representation::RepresentationInput;

macro_rules! numeric_id {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(u64);

        impl $name {
            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }

            pub(crate) const fn new(value: u64) -> Self {
                Self(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

numeric_id!(SessionId);
numeric_id!(QueryRevision);
numeric_id!(StoreRevision);
numeric_id!(SnapshotSequence);
numeric_id!(ItemRevision);
numeric_id!(ProducerEpoch);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId(Arc<str>);

impl SourceId {
    #[must_use]
    pub fn new(value: impl Into<Arc<str>>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SourceId").field(&self.as_str()).finish()
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId {
    source: SourceId,
    key: Arc<OsStr>,
}

impl ItemId {
    #[must_use]
    pub fn new(source: SourceId, key: impl Into<OsString>) -> Self {
        let key = key.into();
        Self {
            source,
            key: Arc::from(key.into_boxed_os_str()),
        }
    }

    #[must_use]
    pub fn source(&self) -> &SourceId {
        &self.source
    }

    #[must_use]
    pub fn key(&self) -> &OsStr {
        &self.key
    }

    /// Returns the key as UTF-8 when the operating-system name is representable.
    #[must_use]
    pub fn key_utf8(&self) -> Option<&str> {
        self.key.to_str()
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemId")
            .field("source", &self.source)
            .field("key", &self.key())
            .finish()
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.source, self.key.to_string_lossy())
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(Arc<str>);

impl FieldId {
    #[must_use]
    pub fn new(value: impl Into<Arc<str>>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for FieldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FieldId").field(&self.as_str()).finish()
    }
}

impl fmt::Display for FieldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldInput {
    id: FieldId,
    values: Vec<String>,
}

impl FieldInput {
    #[must_use]
    pub fn new(id: impl Into<Arc<str>>, value: impl Into<String>) -> Self {
        Self {
            id: FieldId::new(id),
            values: vec![value.into()],
        }
    }

    #[must_use]
    pub fn many<I, S>(id: impl Into<Arc<str>>, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            id: FieldId::new(id),
            values: values.into_iter().map(Into::into).collect(),
        }
    }

    #[must_use]
    pub fn id(&self) -> &FieldId {
        &self.id
    }

    #[must_use]
    pub fn values(&self) -> &[String] {
        &self.values
    }

    pub(crate) fn into_parts(self) -> (FieldId, Vec<String>) {
        (self.id, self.values)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    key: OsString,
    fields: Vec<FieldInput>,
    representations: Vec<RepresentationInput>,
    rank_hint: i64,
}

impl Item {
    #[must_use]
    pub fn new(key: impl Into<OsString>) -> Self {
        Self {
            key: key.into(),
            fields: Vec::new(),
            representations: Vec::new(),
            rank_hint: 0,
        }
    }

    #[must_use]
    pub fn field(mut self, id: impl Into<Arc<str>>, value: impl Into<String>) -> Self {
        self.fields.push(FieldInput::new(id, value));
        self
    }

    #[must_use]
    pub fn field_values<I, S>(mut self, id: impl Into<Arc<str>>, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fields.push(FieldInput::many(id, values));
        self
    }

    /// Sets a caller-provided prior used only after two candidates have the
    /// same search [`Score`](crate::Score).
    ///
    /// Larger values sort first. The default is zero, and the value cannot
    /// move a weaker match ahead of a stronger tier or lower-cost match. This
    /// makes the hint suitable for optional usage or directory-context
    /// signals while preserving the search-quality ordering. Callers remain
    /// responsible for bounding and versioning the signal they supply.
    #[must_use]
    pub const fn rank_hint(mut self, rank_hint: i64) -> Self {
        self.rank_hint = rank_hint;
        self
    }

    /// Registers a reading or curated alias on the same candidate ID.
    #[must_use]
    pub fn representation(mut self, representation: RepresentationInput) -> Self {
        self.representations.push(representation);
        self
    }

    #[must_use]
    pub fn key(&self) -> &OsStr {
        &self.key
    }

    #[must_use]
    pub fn fields(&self) -> &[FieldInput] {
        &self.fields
    }

    #[must_use]
    pub fn representations(&self) -> &[RepresentationInput] {
        &self.representations
    }

    pub(crate) fn into_parts(self) -> (OsString, Vec<FieldInput>, Vec<RepresentationInput>, i64) {
        (self.key, self.fields, self.representations, self.rank_hint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Normalization {
    pub case_sensitive: bool,
    pub kana_equivalent: bool,
    pub width_equivalent: bool,
}

impl Default for Normalization {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            kana_equivalent: true,
            width_equivalent: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlignmentCosts {
    pub gap_open: u32,
    pub gap_extend: u32,
    pub leading: u32,
    pub trailing: u32,
    pub boundary_bonus: u32,
    pub uppercase_boundary_bonus: u32,
    pub prefix_interpretation: u32,
}

impl Default for AlignmentCosts {
    fn default() -> Self {
        Self {
            gap_open: 6,
            gap_extend: 2,
            leading: 1,
            trailing: 0,
            boundary_bonus: 4,
            uppercase_boundary_bonus: 5,
            prefix_interpretation: 12,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchProfile {
    field_costs: Vec<(FieldId, u32)>,
    protected_original_exact_fields: Vec<FieldId>,
    identifier_typo_fields: Vec<(FieldId, crate::typo::TypoConfig)>,
    default_field_cost: u32,
    costs: AlignmentCosts,
    romaji_typo: Option<crate::typo::TypoConfig>,
    and_aggregation: AndAggregation,
}

/// How independently matched AND terms contribute to one candidate score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AndAggregation {
    /// Historical behavior: sum term costs and keep every multi-term result in
    /// the general tier.
    Sum,
    /// Use the weakest term tier and charge once for every additional original
    /// field value needed to satisfy the query.
    WorstTier { value_switch_cost: u32 },
}

impl Default for AndAggregation {
    fn default() -> Self {
        Self::WorstTier {
            value_switch_cost: 12,
        }
    }
}

impl SearchProfile {
    #[must_use]
    pub fn field_cost(mut self, field: impl Into<Arc<str>>, cost: u32) -> Self {
        let id = FieldId::new(field);
        if let Some((_, current)) = self.field_costs.iter_mut().find(|(known, _)| known == &id) {
            *current = cost;
        } else {
            self.field_costs.push((id, cost));
        }
        self
    }

    #[must_use]
    pub const fn default_field_cost(mut self, cost: u32) -> Self {
        self.default_field_cost = cost;
        self
    }

    #[must_use]
    pub const fn alignment_costs(mut self, costs: AlignmentCosts) -> Self {
        self.costs = costs;
        self
    }

    #[must_use]
    pub const fn and_aggregation(mut self, aggregation: AndAggregation) -> Self {
        self.and_aggregation = aggregation;
        self
    }

    /// Places a single-term byte-exact match in this field in the highest rank tier.
    #[must_use]
    pub fn protect_original_exact(mut self, field: impl Into<Arc<str>>) -> Self {
        let field = FieldId::new(field);
        if !self
            .protected_original_exact_fields
            .iter()
            .any(|known| known == &field)
        {
            self.protected_original_exact_fields.push(field);
        }
        self
    }

    /// Enables bounded typo correction only for explicitly tagged romaji readings.
    #[must_use]
    pub const fn romaji_typo(mut self, config: crate::typo::TypoConfig) -> Self {
        self.romaji_typo = Some(config);
        self
    }

    /// Enables bounded whole-value ASCII typo correction for one original field.
    ///
    /// The ranker still rejects protected terms, non-letter values, and values
    /// shorter than the configured minimum. Callers must opt each field in so
    /// path, extension, and metadata values do not silently become correctable.
    #[must_use]
    pub fn identifier_typo_field(
        mut self,
        field: impl Into<Arc<str>>,
        config: crate::typo::TypoConfig,
    ) -> Self {
        let id = FieldId::new(field);
        if let Some((_, current)) = self
            .identifier_typo_fields
            .iter_mut()
            .find(|(known, _)| known == &id)
        {
            *current = config;
        } else {
            self.identifier_typo_fields.push((id, config));
        }
        self
    }

    pub(crate) const fn romaji_typo_config(&self) -> Option<crate::typo::TypoConfig> {
        self.romaji_typo
    }

    pub(crate) fn identifier_typo_config(
        &self,
        field: &FieldId,
    ) -> Option<crate::typo::TypoConfig> {
        self.identifier_typo_fields
            .iter()
            .find_map(|(known, config)| (known == field).then_some(*config))
    }

    pub(crate) fn cost_for(&self, field: &FieldId) -> u32 {
        self.field_costs
            .iter()
            .find_map(|(id, cost)| (id == field).then_some(*cost))
            .unwrap_or(self.default_field_cost)
    }

    pub(crate) const fn costs(&self) -> AlignmentCosts {
        self.costs
    }

    pub(crate) const fn and_aggregation_config(&self) -> AndAggregation {
        self.and_aggregation
    }

    pub(crate) fn protects_original_exact(&self, field: &FieldId) -> bool {
        self.protected_original_exact_fields
            .iter()
            .any(|known| known == field)
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub normalization: Normalization,
    pub profile: SearchProfile,
    pub store_limits: StoreLimits,
    pub result_limit: NonZeroUsize,
    pub command_capacity: NonZeroUsize,
    pub worker_count: NonZeroUsize,
    pub snapshot_batch: NonZeroUsize,
    /// Maximum previous-query matches scheduled before the complete scan when
    /// the new query only appends to the existing terms. Zero disables this
    /// priority hint. Every candidate is still evaluated for the new query.
    pub query_extension_priority_limit: usize,
    pub query_limits: QueryLimits,
    pub shutdown_timeout: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let worker_count = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
        Self {
            normalization: Normalization::default(),
            profile: SearchProfile::default(),
            store_limits: StoreLimits::default(),
            result_limit: NonZeroUsize::new(50).expect("50 is non-zero"),
            command_capacity: NonZeroUsize::new(256).expect("256 is non-zero"),
            worker_count,
            snapshot_batch: NonZeroUsize::new(256).expect("256 is non-zero"),
            query_extension_priority_limit: 64,
            query_limits: QueryLimits::default(),
            shutdown_timeout: Duration::from_secs(5),
        }
    }
}

/// Bound on stored and provider-generated representations for one item.
pub(crate) const MAX_REPRESENTATIONS_PER_ITEM: usize = 16;

/// Hard limits checked before searchable text is normalized or indexed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreLimits {
    pub max_batch_mutations: usize,
    pub max_item_key_bytes: usize,
    pub max_fields_per_item: usize,
    pub max_field_id_bytes: usize,
    pub max_values_per_field: usize,
    pub max_value_bytes: usize,
    pub max_value_chars: usize,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            max_batch_mutations: 4_096,
            max_item_key_bytes: 4_096,
            max_fields_per_item: 64,
            max_field_id_bytes: 256,
            max_values_per_field: 64,
            max_value_bytes: 1_048_576,
            max_value_chars: 262_144,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpretationKind {
    Literal,
    Kana,
    DictionaryExact,
    DictionaryPrefix,
}

/// The first, lexicographically compared part of a search score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RankTier(u8);

impl RankTier {
    pub const ORIGINAL_EXACT: Self = Self(0);
    pub const NORMALIZED_EXACT: Self = Self(1);
    pub const READING_EXACT: Self = Self(2);
    pub const ALIAS_EXACT: Self = Self(3);
    pub const WORD: Self = Self(4);
    pub const PREFIX: Self = Self(5);
    pub const CORRECTED: Self = Self(6);
    pub const GENERAL: Self = Self(7);

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Score {
    tier: RankTier,
    cost: u32,
}

impl Score {
    #[must_use]
    pub const fn cost(self) -> u32 {
        self.cost
    }

    #[must_use]
    pub const fn tier(self) -> RankTier {
        self.tier
    }

    #[cfg(test)]
    pub(crate) const fn new(cost: u32) -> Self {
        Self {
            tier: RankTier::GENERAL,
            cost,
        }
    }

    pub(crate) const fn ranked(tier: RankTier, cost: u32) -> Self {
        Self { tier, cost }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MatchQuality {
    OriginalExact,
    NormalizedExact,
    ReadingExact,
    AliasExact,
    GeneratedReading,
    MixedReading,
    Word,
    Prefix,
    Contiguous,
    Subsequence,
    Corrected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransformationReason {
    Literal,
    Kana,
    Prediction,
    LongVowel,
    Sokuon,
    SmallKana,
    DictionaryExact,
    DictionaryPrefix,
    Reading,
    GeneratedReading,
    Alias,
    Typing,
    ConsonantAbbreviation,
    Typo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeatureCosts {
    pub alignment: u32,
    pub field: u32,
    pub representation: u32,
    pub typing: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchEvidence {
    query_term: Arc<str>,
    query_range: Range<usize>,
    field_id: FieldId,
    value_index: usize,
    interpretation: InterpretationKind,
    quality: MatchQuality,
    reasons: Vec<TransformationReason>,
    original_ranges: Vec<Range<usize>>,
    costs: FeatureCosts,
    provider: Option<crate::representation::ProviderIdentity>,
    representation_kind: Option<crate::representation::RepresentationKind>,
    representation_confidence: Option<crate::representation::Confidence>,
    typo_steps: Vec<crate::typo::TypoStep>,
}

impl MatchEvidence {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        query_term: impl Into<Arc<str>>,
        query_range: Range<usize>,
        field_id: FieldId,
        value_index: usize,
        interpretation: InterpretationKind,
        quality: MatchQuality,
        reasons: Vec<TransformationReason>,
        original_ranges: Vec<Range<usize>>,
        costs: FeatureCosts,
    ) -> Self {
        Self {
            query_term: query_term.into(),
            query_range,
            field_id,
            value_index,
            interpretation,
            quality,
            reasons,
            original_ranges,
            costs,
            provider: None,
            representation_kind: None,
            representation_confidence: None,
            typo_steps: Vec::new(),
        }
    }

    pub(crate) fn with_representation(
        mut self,
        kind: crate::representation::RepresentationKind,
        provider: crate::representation::ProviderIdentity,
        confidence: crate::representation::Confidence,
        typo_steps: Vec<crate::typo::TypoStep>,
    ) -> Self {
        self.representation_kind = Some(kind);
        self.provider = Some(provider);
        self.representation_confidence = Some(confidence);
        self.typo_steps = typo_steps;
        self
    }

    pub(crate) fn with_typo_steps(mut self, typo_steps: Vec<crate::typo::TypoStep>) -> Self {
        self.typo_steps = typo_steps;
        self
    }

    #[must_use]
    pub fn query_term(&self) -> &str {
        &self.query_term
    }

    #[must_use]
    pub const fn query_range(&self) -> &Range<usize> {
        &self.query_range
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
    pub const fn interpretation(&self) -> InterpretationKind {
        self.interpretation
    }

    #[must_use]
    pub const fn quality(&self) -> MatchQuality {
        self.quality
    }

    #[must_use]
    pub fn reasons(&self) -> &[TransformationReason] {
        &self.reasons
    }

    #[must_use]
    pub fn original_ranges(&self) -> &[Range<usize>] {
        &self.original_ranges
    }

    #[must_use]
    pub const fn costs(&self) -> FeatureCosts {
        self.costs
    }

    #[must_use]
    pub fn provider(&self) -> Option<&crate::representation::ProviderIdentity> {
        self.provider.as_ref()
    }

    #[must_use]
    pub const fn representation_kind(&self) -> Option<crate::representation::RepresentationKind> {
        self.representation_kind
    }

    #[must_use]
    pub const fn representation_confidence(&self) -> Option<crate::representation::Confidence> {
        self.representation_confidence
    }

    #[must_use]
    pub fn typo_steps(&self) -> &[crate::typo::TypoStep] {
        &self.typo_steps
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Highlight {
    field_id: FieldId,
    value_index: usize,
    byte_range: Range<usize>,
}

impl Highlight {
    pub(crate) fn new(field_id: FieldId, value_index: usize, byte_range: Range<usize>) -> Self {
        Self {
            field_id,
            value_index,
            byte_range,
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
    pub const fn byte_range(&self) -> &Range<usize> {
        &self.byte_range
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceState {
    Loading,
    Ready,
    Failed(String),
}

/// Readings and aliases can lag behind discovery of the original candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepresentationState {
    Disabled,
    Building {
        generation: u64,
        completed: usize,
        pending: usize,
    },
    Ready {
        generation: u64,
    },
    Failed {
        generation: u64,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceMode {
    Live,
    Atomic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Complete,
    Partial { remaining: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Limitation {
    ExpansionTruncated { term: String, omitted: usize },
    ResourceLimit { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    Upsert(Item),
    Remove(OsString),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Batch {
    mutations: Vec<Mutation>,
}

impl Batch {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn upsert(mut self, item: Item) -> Self {
        self.mutations.push(Mutation::Upsert(item));
        self
    }

    #[must_use]
    pub fn remove(mut self, key: impl Into<OsString>) -> Self {
        self.mutations.push(Mutation::Remove(key.into()));
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mutations.is_empty()
    }

    pub(crate) fn into_mutations(self) -> Vec<Mutation> {
        self.mutations
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyAck {
    pub store_revision: StoreRevision,
}

#[derive(Debug, Clone)]
pub struct Snapshot(pub(crate) Arc<SnapshotData>);

#[derive(Debug)]
pub(crate) struct SnapshotData {
    pub session_id: SessionId,
    pub query_revision: QueryRevision,
    pub store_revision: StoreRevision,
    pub sequence: SnapshotSequence,
    pub results: Vec<SearchResult>,
    pub known_items: usize,
    pub evaluated_items: usize,
    pub matched_items: usize,
    pub coverage: Coverage,
    pub source_states: Vec<(SourceId, SourceState)>,
    pub representation_states: Vec<(SourceId, RepresentationState)>,
    pub limitations: Vec<Limitation>,
    pub versions: VersionStamp,
    pub diagnostics: SearchDiagnostics,
}

/// Timings for one query generation. Worker time is summed across workers;
/// publication timings describe the most recently published snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SearchDiagnostics {
    pub item_snapshot: std::time::Duration,
    pub priority_selection: std::time::Duration,
    pub priority_items: usize,
    /// Previous-query matches scheduled early for an append-only query edit.
    /// These are priority hints only and are rescored under the new query.
    pub query_extension_priority_items: usize,
    pub worker_score: std::time::Duration,
    pub cache_scan: std::time::Duration,
    pub top_k_selection: std::time::Duration,
    pub top_k_trace: std::time::Duration,
    pub publish_build: std::time::Duration,
    pub publish_count: usize,
    pub cache_entries: usize,
    pub traced_results: usize,
    pub trace_cache_hits: usize,
    pub trace_cache_misses: usize,
    pub query_elapsed: std::time::Duration,
}

/// On-demand retained payload accounting for the current coordinator state.
///
/// These values count known `String`/`Vec` capacities and tree entry payloads.
/// They exclude allocator rounding and metadata, BTree node overhead, transient
/// worker evaluation buffers, and any expander that cannot report its retained
/// dictionary payload. Worker scratch is sampled at progress-batch boundaries;
/// channel slots count their type payload capacities, without channel metadata.
/// Shared candidate `Arc`s are counted once in
/// the corpus, rather than again through the cache or latest Snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemoryDiagnostics {
    pub corpus_items: usize,
    pub staged_items: usize,
    /// Number of field and derived-text views retained by prepared candidates.
    pub prepared_text_views_total: usize,
    /// Number of distinct immutable original/normalized text storages backing
    /// those views. Overlapping field values may share one storage.
    pub prepared_text_storages_distinct: usize,
    pub prepared_representations_total: usize,
    pub prepared_representations_distinct: usize,
    pub parent_representation_intern_hits: usize,
    pub parent_representation_intern_misses: usize,
    pub parent_representation_intern_evictions: usize,
    pub item_key_payload_bytes: usize,
    pub original_text_capacity_bytes: usize,
    pub derived_text_capacity_bytes: usize,
    pub prepared_char_capacity_bytes: usize,
    pub origin_span_capacity_bytes: usize,
    pub corpus_header_payload_bytes: usize,
    pub candidate_order_payload_bytes: usize,
    /// Distinct pointer-array payload in the previous and current candidate
    /// order versions during the last visible item update; not counted again
    /// in `counted_payload_bytes` because the previous version may be gone.
    pub candidate_order_last_update_pair_payload_bytes: usize,
    pub index_tracking_payload_bytes: usize,
    pub index_key_capacity_bytes: usize,
    pub index_posting_payload_bytes: usize,
    pub cache_entry_payload_bytes: usize,
    pub queued_job_header_capacity_bytes: usize,
    pub worker_channel_slot_payload_bytes: usize,
    pub worker_scratch_capacity_bytes: usize,
    pub latest_snapshot_payload_bytes: usize,
    pub dictionary_payload_bytes: Option<usize>,
}

impl MemoryDiagnostics {
    /// Sum of the counted payload categories; missing dictionary memory is
    /// excluded, not interpreted as zero.
    #[must_use]
    pub const fn counted_payload_bytes(self) -> usize {
        self.item_key_payload_bytes
            + self.original_text_capacity_bytes
            + self.derived_text_capacity_bytes
            + self.prepared_char_capacity_bytes
            + self.origin_span_capacity_bytes
            + self.corpus_header_payload_bytes
            + self.candidate_order_payload_bytes
            + self.index_tracking_payload_bytes
            + self.index_key_capacity_bytes
            + self.index_posting_payload_bytes
            + self.cache_entry_payload_bytes
            + self.queued_job_header_capacity_bytes
            + self.worker_channel_slot_payload_bytes
            + self.worker_scratch_capacity_bytes
            + self.latest_snapshot_payload_bytes
            + match self.dictionary_payload_bytes {
                Some(bytes) => bytes,
                None => 0,
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionStamp {
    corpus: StoreRevision,
    dictionary: u64,
    normalizer: u64,
    ranking: u64,
    candidate_index: u64,
}

impl VersionStamp {
    pub(crate) const fn new(corpus: StoreRevision, dictionary: u64) -> Self {
        Self {
            corpus,
            dictionary,
            normalizer: 1,
            ranking: 1,
            candidate_index: 0,
        }
    }

    pub(crate) const fn with_candidate_index(mut self, generation: u64) -> Self {
        self.candidate_index = generation;
        self
    }

    #[must_use]
    pub const fn corpus(self) -> StoreRevision {
        self.corpus
    }

    #[must_use]
    pub const fn dictionary(self) -> u64 {
        self.dictionary
    }

    #[must_use]
    pub const fn normalizer(self) -> u64 {
        self.normalizer
    }

    #[must_use]
    pub const fn ranking(self) -> u64 {
        self.ranking
    }

    #[must_use]
    pub const fn candidate_index(self) -> u64 {
        self.candidate_index
    }
}

impl Snapshot {
    #[must_use]
    pub fn session_id(&self) -> SessionId {
        self.0.session_id
    }

    #[must_use]
    pub fn query_revision(&self) -> QueryRevision {
        self.0.query_revision
    }

    #[must_use]
    pub fn store_revision(&self) -> StoreRevision {
        self.0.store_revision
    }

    #[must_use]
    pub fn sequence(&self) -> SnapshotSequence {
        self.0.sequence
    }

    #[must_use]
    pub fn results(&self) -> &[SearchResult] {
        &self.0.results
    }

    #[must_use]
    pub fn known_items(&self) -> usize {
        self.0.known_items
    }

    #[must_use]
    pub fn evaluated_items(&self) -> usize {
        self.0.evaluated_items
    }

    #[must_use]
    pub fn matched_items(&self) -> usize {
        self.0.matched_items
    }

    #[must_use]
    pub fn coverage(&self) -> Coverage {
        self.0.coverage
    }

    #[must_use]
    pub fn source_states(&self) -> &[(SourceId, SourceState)] {
        &self.0.source_states
    }

    #[must_use]
    pub fn representation_states(&self) -> &[(SourceId, RepresentationState)] {
        &self.0.representation_states
    }

    #[must_use]
    pub fn limitations(&self) -> &[Limitation] {
        &self.0.limitations
    }

    #[must_use]
    pub fn versions(&self) -> VersionStamp {
        self.0.versions
    }

    #[must_use]
    pub fn diagnostics(&self) -> SearchDiagnostics {
        self.0.diagnostics
    }
}

impl SnapshotData {
    pub(crate) fn retained_payload_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.results.capacity() * std::mem::size_of::<SearchResult>()
            + self.source_states.capacity() * std::mem::size_of::<(SourceId, SourceState)>()
            + self.representation_states.capacity()
                * std::mem::size_of::<(SourceId, RepresentationState)>()
            + self.limitations.capacity() * std::mem::size_of::<Limitation>();
        for result in &self.results {
            bytes += result.highlights.len() * std::mem::size_of::<Highlight>();
            bytes += result.evidence.len() * std::mem::size_of::<MatchEvidence>();
            for evidence in result.evidence.iter() {
                bytes += evidence.reasons.capacity() * std::mem::size_of::<TransformationReason>();
                bytes += evidence.original_ranges.capacity() * std::mem::size_of::<Range<usize>>();
                bytes +=
                    evidence.typo_steps.capacity() * std::mem::size_of::<crate::typo::TypoStep>();
            }
        }
        for (_, state) in &self.source_states {
            if let SourceState::Failed(detail) = state {
                bytes += detail.capacity();
            }
        }
        for (_, state) in &self.representation_states {
            if let RepresentationState::Failed { detail, .. } = state {
                bytes += detail.capacity();
            }
        }
        for limitation in &self.limitations {
            bytes += match limitation {
                Limitation::ExpansionTruncated { term, .. } => term.capacity(),
                Limitation::ResourceLimit { detail } => detail.capacity(),
            };
        }
        bytes
    }
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub(crate) item: Arc<crate::store::PreparedItem>,
    pub(crate) score: Score,
    pub(crate) highlights: Arc<[Highlight]>,
    pub(crate) evidence: Arc<[MatchEvidence]>,
}

impl SearchResult {
    #[must_use]
    pub fn item_id(&self) -> &ItemId {
        &self.item.id
    }

    #[must_use]
    pub fn item_revision(&self) -> ItemRevision {
        self.item.revision
    }

    #[must_use]
    pub const fn score(&self) -> Score {
        self.score
    }

    #[must_use]
    pub fn highlights(&self) -> &[Highlight] {
        &self.highlights
    }

    #[must_use]
    pub fn evidence(&self) -> &[MatchEvidence] {
        &self.evidence
    }

    #[must_use]
    pub fn field_value(&self, field: &str, value_index: usize) -> Option<&str> {
        self.item
            .fields
            .iter()
            .find(|candidate| candidate.id.as_str() == field)
            .and_then(|field| field.values.get(value_index))
            .map(crate::normalize::PreparedText::original)
    }

    pub fn field_ids(&self) -> impl ExactSizeIterator<Item = &FieldId> {
        self.item.fields.iter().map(|field| &field.id)
    }

    #[must_use]
    pub fn field_value_count(&self, field: &str) -> usize {
        self.item
            .fields
            .iter()
            .find(|candidate| candidate.id.as_str() == field)
            .map_or(0, |field| field.values.len())
    }

    #[must_use]
    pub fn rank_hint(&self) -> i64 {
        self.item.rank_hint
    }
}
