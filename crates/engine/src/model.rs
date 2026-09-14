use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use crate::query::QueryLimits;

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
    key: Arc<str>,
}

impl ItemId {
    #[must_use]
    pub fn new(source: SourceId, key: impl Into<Arc<str>>) -> Self {
        Self {
            source,
            key: key.into(),
        }
    }

    #[must_use]
    pub fn source(&self) -> &SourceId {
        &self.source
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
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
        write!(f, "{}:{}", self.source, self.key)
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
    key: String,
    fields: Vec<FieldInput>,
    rank_hint: i64,
}

impl Item {
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            fields: Vec::new(),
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

    #[must_use]
    pub const fn rank_hint(mut self, rank_hint: i64) -> Self {
        self.rank_hint = rank_hint;
        self
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub fn fields(&self) -> &[FieldInput] {
        &self.fields
    }

    pub(crate) fn into_parts(self) -> (String, Vec<FieldInput>, i64) {
        (self.key, self.fields, self.rank_hint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    default_field_cost: u32,
    costs: AlignmentCosts,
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

    pub(crate) fn cost_for(&self, field: &FieldId) -> u32 {
        self.field_costs
            .iter()
            .find_map(|(id, cost)| (id == field).then_some(*cost))
            .unwrap_or(self.default_field_cost)
    }

    pub(crate) const fn costs(&self) -> AlignmentCosts {
        self.costs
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
            query_limits: QueryLimits::default(),
            shutdown_timeout: Duration::from_secs(5),
        }
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Score(u32);

impl Score {
    #[must_use]
    pub const fn cost(self) -> u32 {
        self.0
    }

    pub(crate) const fn new(cost: u32) -> Self {
        Self(cost)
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
    Remove(String),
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
    pub fn remove(mut self, key: impl Into<String>) -> Self {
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
    pub limitations: Vec<Limitation>,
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
    pub fn limitations(&self) -> &[Limitation] {
        &self.0.limitations
    }
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub(crate) item: Arc<crate::store::PreparedItem>,
    pub(crate) score: Score,
    pub(crate) highlights: Vec<Highlight>,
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
    pub fn field_value(&self, field: &str, value_index: usize) -> Option<&str> {
        self.item
            .fields
            .iter()
            .find(|candidate| candidate.id.as_str() == field)
            .and_then(|field| field.values.get(value_index))
            .map(|value| value.original.as_str())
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
