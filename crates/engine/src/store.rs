use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use thiserror::Error;

use crate::joint::JointCandidate;
use crate::model::{
    Batch, FieldId, Item, ItemId, ItemRevision, MAX_REPRESENTATIONS_PER_ITEM, MemoryDiagnostics,
    Mutation, Normalization, ProducerEpoch, ReplaceMode, RepresentationState, SourceId,
    SourceState, StoreLimits, StoreRevision,
};
use crate::normalize::{PreparedChar, PreparedText, prepare, prepare_related};
use crate::representation::{
    CandidateText, OriginSpan, ProviderIdentity, RepresentationKind, RepresentationLimits,
};

#[derive(Debug, Clone)]
pub(crate) struct PreparedItem {
    pub id: ItemId,
    pub revision: ItemRevision,
    pub fields: Vec<PreparedField>,
    pub representations: Vec<Arc<PreparedRepresentation>>,
    pub rank_hint: i64,
    retired: RetiredFlag,
}

/// Set once the Store stops returning this version. Only the coordinator
/// thread writes and reads it, so Relaxed is enough.
#[derive(Debug, Default)]
struct RetiredFlag(AtomicBool);

impl Clone for RetiredFlag {
    // A clone is a new version that has not been replaced yet.
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedField {
    pub id: FieldId,
    pub values: Vec<PreparedText>,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedRepresentation {
    pub kind: RepresentationKind,
    pub text: PreparedText,
    pub origins: Vec<OriginSpan>,
    pub provider: ProviderIdentity,
    pub confidence: crate::representation::Confidence,
    pub cost: u32,
    pub joint: Option<JointCandidate>,
}

const MAX_PARENT_INTERN_KEYS: usize = 4_096;
const MAX_PARENT_INTERN_COLLISIONS: usize = 4;
const MAX_PARENT_INTERN_SOURCE_BYTES: usize = 512;
const MAX_PARENT_INTERN_RETAINED_SOURCE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
struct ParentInternEntry {
    original_parent: Arc<str>,
    representation: Weak<PreparedRepresentation>,
}

#[derive(Debug, Default)]
struct ParentRepresentationInterner {
    hash_builder: RandomState,
    entries: HashMap<u64, Vec<ParentInternEntry>>,
    insertion_order: VecDeque<u64>,
    retained_source_bytes: usize,
    hits: usize,
    misses: usize,
    evictions: usize,
}

impl ParentRepresentationInterner {
    fn get_or_prepare(
        &mut self,
        input: crate::representation::RepresentationInput,
        original_parent: &PreparedText,
        normalization: Normalization,
    ) -> Arc<PreparedRepresentation> {
        if original_parent.original().len() > MAX_PARENT_INTERN_SOURCE_BYTES {
            self.misses += 1;
            return Arc::new(PreparedRepresentation::from_input(
                input,
                normalization,
                Some(original_parent),
            ));
        }
        let key = self
            .hash_builder
            .hash_one((normalization, original_parent.original(), &input));
        if let Some(entries) = self.entries.get_mut(&key) {
            let prior_source_bytes = entries
                .iter()
                .map(|entry| entry.original_parent.len())
                .sum::<usize>();
            entries.retain(|entry| entry.representation.strong_count() > 0);
            self.retained_source_bytes -= prior_source_bytes
                - entries
                    .iter()
                    .map(|entry| entry.original_parent.len())
                    .sum::<usize>();
            for entry in entries {
                if entry.original_parent.as_ref() == original_parent.original()
                    && let Some(shared) = entry.representation.upgrade()
                    && shared.kind == input.kind()
                    && shared.text.original() == input.text()
                    && shared.origins == input.origins()
                    && shared.provider == *input.provider()
                    && shared.confidence == input.confidence()
                    && shared.cost == input.cost()
                {
                    self.hits += 1;
                    return shared;
                }
            }
        }
        self.misses += 1;
        let prepared = Arc::new(PreparedRepresentation::from_input(
            input,
            normalization,
            Some(original_parent),
        ));
        if self
            .entries
            .get(&key)
            .is_some_and(|entries| entries.len() >= MAX_PARENT_INTERN_COLLISIONS)
        {
            return prepared;
        }
        while (!self.entries.contains_key(&key) && self.entries.len() >= MAX_PARENT_INTERN_KEYS)
            || self.retained_source_bytes + original_parent.original().len()
                > MAX_PARENT_INTERN_RETAINED_SOURCE_BYTES
        {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(entries) = self.entries.remove(&oldest) {
                self.retained_source_bytes -= entries
                    .iter()
                    .map(|entry| entry.original_parent.len())
                    .sum::<usize>();
                self.evictions += 1;
            }
        }
        if !self.entries.contains_key(&key) {
            self.insertion_order.push_back(key);
        }
        self.retained_source_bytes += original_parent.original().len();
        self.entries
            .entry(key)
            .or_default()
            .push(ParentInternEntry {
                original_parent: Arc::from(original_parent.original()),
                representation: Arc::downgrade(&prepared),
            });
        prepared
    }

    fn retained_payload_lower_bound(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(u64, Vec<ParentInternEntry>)>()
            + self.insertion_order.capacity() * std::mem::size_of::<u64>()
            + self
                .entries
                .values()
                .map(|entries| {
                    entries.capacity() * std::mem::size_of::<ParentInternEntry>()
                        + entries
                            .iter()
                            .map(|entry| entry.original_parent.len())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

impl PreparedItem {
    fn from_input(
        source: &SourceId,
        item: Item,
        revision: ItemRevision,
        normalization: Normalization,
        active_provider: Option<&ProviderIdentity>,
        ever_had_provider: bool,
        parent_interner: &mut ParentRepresentationInterner,
    ) -> Self {
        let (key, fields, mut representations, rank_hint) = item.into_parts();
        if ever_had_provider {
            representations.retain(|entry| {
                active_provider.is_some_and(|provider| entry.provider() == provider)
            });
        }
        let mut field_shapes = Vec::with_capacity(fields.len());
        let mut values = Vec::new();
        for field in fields {
            let (id, field_values) = field.into_parts();
            field_shapes.push((id, field_values.len()));
            values.extend(field_values);
        }
        let mut values = prepare_related(values, normalization).into_iter();
        let fields: Vec<PreparedField> = field_shapes
            .into_iter()
            .map(|(id, value_count)| PreparedField {
                id,
                values: values.by_ref().take(value_count).collect(),
            })
            .collect();
        debug_assert!(values.next().is_none());
        let parent_value = fields
            .iter()
            .find(|field: &&PreparedField| field.id.as_str() == "parent")
            .and_then(|field| field.values.first());
        let representations = representations
            .into_iter()
            .map(|representation| {
                if let Some(parent_value) = parent_value
                    && representation.origins().iter().all(|origin| {
                        origin.field_id().as_str() == "parent" && origin.value_index() == 0
                    })
                {
                    parent_interner.get_or_prepare(representation, parent_value, normalization)
                } else {
                    let original = representation.origins().first().and_then(|origin| {
                        fields
                            .iter()
                            .find(|field| &field.id == origin.field_id())
                            .and_then(|field| field.values.get(origin.value_index()))
                    });
                    Arc::new(PreparedRepresentation::from_input(
                        representation,
                        normalization,
                        original,
                    ))
                }
            })
            .collect();
        Self {
            id: ItemId::new(source.clone(), key),
            revision,
            fields,
            representations,
            rank_hint,
            retired: RetiredFlag::default(),
        }
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.0.load(Ordering::Relaxed)
    }
}

fn retire(retired: &mut Vec<Arc<PreparedItem>>, item: Arc<PreparedItem>) {
    item.retired.0.store(true, Ordering::Relaxed);
    retired.push(item);
}

impl PreparedRepresentation {
    fn from_input(
        representation: crate::representation::RepresentationInput,
        normalization: Normalization,
        original: Option<&PreparedText>,
    ) -> Self {
        let (kind, text, origins, provider, confidence, cost) = representation.into_parts();
        let text = prepare(text, normalization);
        let joint = if matches!(
            kind,
            RepresentationKind::ReadingKana
                | RepresentationKind::ReadingMixed
                | RepresentationKind::ReadingRomaji
                | RepresentationKind::ReadingMixedRomaji
        ) {
            original.and_then(|original| JointCandidate::from_reading(original, &text, &origins))
        } else {
            None
        };
        Self {
            kind,
            text,
            origins,
            provider,
            confidence,
            cost,
            joint,
        }
    }
}

fn validate_input(item: &Item, limits: StoreLimits) -> Result<(), StoreError> {
    let key = item.key();
    let key_bytes = key.as_encoded_bytes().len();
    let key_display = || key.to_string_lossy().into_owned();
    if key.is_empty() {
        return Err(StoreError::EmptyItemKey);
    }
    if key_bytes > limits.max_item_key_bytes {
        return Err(StoreError::ItemKeyTooLong {
            limit: limits.max_item_key_bytes,
            actual: key_bytes,
        });
    }
    if item.fields().is_empty() {
        return Err(StoreError::NoFields { key: key_display() });
    }
    if item.fields().len() > limits.max_fields_per_item {
        return Err(StoreError::TooManyFields {
            key: key_display(),
            limit: limits.max_fields_per_item,
            actual: item.fields().len(),
        });
    }
    let mut seen = BTreeSet::<&FieldId>::new();
    for field in item.fields() {
        if field.id().as_str().len() > limits.max_field_id_bytes {
            return Err(StoreError::FieldIdTooLong {
                key: key_display(),
                limit: limits.max_field_id_bytes,
                actual: field.id().as_str().len(),
            });
        }
        if !seen.insert(field.id()) {
            return Err(StoreError::DuplicateField {
                key: key_display(),
                field: field.id().clone(),
            });
        }
        if field.values().is_empty() {
            return Err(StoreError::NoFieldValues {
                key: key_display(),
                field: field.id().clone(),
            });
        }
        if field.values().len() > limits.max_values_per_field {
            return Err(StoreError::TooManyFieldValues {
                key: key_display(),
                field: field.id().clone(),
                limit: limits.max_values_per_field,
                actual: field.values().len(),
            });
        }
        for value in field.values() {
            let chars = value.chars().count();
            if value.len() > limits.max_value_bytes || chars > limits.max_value_chars {
                return Err(StoreError::FieldValueTooLong {
                    key: key_display(),
                    field: field.id().clone(),
                    byte_limit: limits.max_value_bytes,
                    actual_bytes: value.len(),
                    char_limit: limits.max_value_chars,
                    actual_chars: chars,
                });
            }
        }
    }
    if item.representations().len() > MAX_REPRESENTATIONS_PER_ITEM {
        return Err(StoreError::TooManyRepresentations {
            key: key_display(),
            actual: item.representations().len(),
            limit: MAX_REPRESENTATIONS_PER_ITEM,
        });
    }
    for representation in item.representations() {
        let Some(origin) = representation.origins().first() else {
            return Err(StoreError::InvalidRepresentation {
                key: key_display(),
                detail: "missing origin".to_owned(),
            });
        };
        let Some(original) = item
            .fields()
            .iter()
            .find(|field| field.id() == origin.field_id())
            .and_then(|field| field.values().get(origin.value_index()))
        else {
            return Err(StoreError::InvalidRepresentation {
                key: key_display(),
                detail: "origin field/value is missing".to_owned(),
            });
        };
        representation
            .validate(
                CandidateText::new(origin.field_id(), origin.value_index(), original),
                RepresentationLimits {
                    max_text_bytes: limits.max_value_bytes,
                    ..RepresentationLimits::default()
                },
            )
            .map_err(|error| StoreError::InvalidRepresentation {
                key: key_display(),
                detail: error.to_string(),
            })?;
    }
    Ok(())
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("source `{0}` already exists")]
    SourceExists(SourceId),
    #[error("source `{0}` does not exist")]
    UnknownSource(SourceId),
    #[error("producer epoch {actual} is stale; current epoch is {current}")]
    StaleEpoch {
        actual: ProducerEpoch,
        current: ProducerEpoch,
    },
    #[error("item key cannot be empty")]
    EmptyItemKey,
    #[error("item key is {actual} bytes; limit is {limit}")]
    ItemKeyTooLong { limit: usize, actual: usize },
    #[error("item `{key}` has no searchable fields")]
    NoFields { key: String },
    #[error("item `{key}` repeats field `{field}`")]
    DuplicateField { key: String, field: FieldId },
    #[error("item `{key}` field `{field}` has no values")]
    NoFieldValues { key: String, field: FieldId },
    #[error("batch has {actual} mutations; limit is {limit}")]
    BatchTooLarge { limit: usize, actual: usize },
    #[error("item `{key}` has {actual} fields; limit is {limit}")]
    TooManyFields {
        key: String,
        limit: usize,
        actual: usize,
    },
    #[error("item `{key}` has a field id of {actual} bytes; limit is {limit}")]
    FieldIdTooLong {
        key: String,
        limit: usize,
        actual: usize,
    },
    #[error("item `{key}` field `{field}` has {actual} values; limit is {limit}")]
    TooManyFieldValues {
        key: String,
        field: FieldId,
        limit: usize,
        actual: usize,
    },
    #[error(
        "item `{key}` field `{field}` value is {actual_bytes} bytes/{actual_chars} chars; limits are {byte_limit} bytes/{char_limit} chars"
    )]
    FieldValueTooLong {
        key: String,
        field: FieldId,
        byte_limit: usize,
        actual_bytes: usize,
        char_limit: usize,
        actual_chars: usize,
    },
    #[error("batch repeats item key `{0}`")]
    DuplicateMutation(String),
    #[error("item `{key}` has {actual} representations; limit is {limit}")]
    TooManyRepresentations {
        key: String,
        actual: usize,
        limit: usize,
    },
    #[error("item `{key}` has an invalid derived representation: {detail}")]
    InvalidRepresentation { key: String, detail: String },
    #[error("candidate {id} version {actual} is stale; current version is {current:?}")]
    StaleItemRevision {
        id: ItemId,
        actual: ItemRevision,
        current: Option<ItemRevision>,
    },
    #[error("source already has an active replacement")]
    ReplaceInProgress,
    #[error("source has no active replacement")]
    NoReplacement,
    #[error("replacement token is stale")]
    StaleReplacement,
}

#[derive(Debug)]
struct SourceRecord {
    epoch: ProducerEpoch,
    state: SourceState,
    representation_state: RepresentationState,
    representation_provider: Option<ProviderIdentity>,
    /// New sources can carry explicit, unmanaged fixture/manual representations.
    /// Once managed, disabled provider epochs cannot accept stale expressions.
    ever_had_provider: bool,
    replacement: Option<Replacement>,
}

#[derive(Debug)]
struct Replacement {
    id: u64,
    mode: ReplaceMode,
    staging: BTreeMap<ItemId, Arc<PreparedItem>>,
}

const ITEM_CHUNK_TARGET: usize = 512;
const ITEM_CHUNK_MAX: usize = ITEM_CHUNK_TARGET * 2;

/// Immutable, ID-ordered candidate groups. Jobs keep an old version alive
/// while the Store replaces only groups touched by visible mutations.
#[derive(Debug, Default)]
pub(crate) struct ItemChunks {
    pub chunks: Vec<Arc<[Arc<PreparedItem>]>>,
    pub len: usize,
}

impl ItemChunks {
    fn affected_chunk(&self, id: &ItemId) -> usize {
        self.chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last.id.cmp(id).is_lt()))
    }

    fn push_split(output: &mut Vec<Arc<[Arc<PreparedItem>]>>, mut items: Vec<Arc<PreparedItem>>) {
        while items.len() > ITEM_CHUNK_MAX {
            let remaining = items.split_off(ITEM_CHUNK_TARGET);
            output.push(Arc::from(items));
            items = remaining;
        }
        if !items.is_empty() {
            output.push(Arc::from(items));
        }
    }

    fn apply(&self, change: &StoreChange) -> Self {
        let mut by_chunk = BTreeMap::<usize, BTreeMap<&ItemId, Option<&Arc<PreparedItem>>>>::new();
        for id in &change.removed {
            by_chunk
                .entry(self.affected_chunk(id))
                .or_default()
                .insert(id, None);
        }
        for item in &change.changed {
            by_chunk
                .entry(self.affected_chunk(&item.id))
                .or_default()
                .insert(&item.id, Some(item));
        }
        let mut next = Vec::with_capacity(self.chunks.len() + by_chunk.len());
        for (index, chunk) in self.chunks.iter().enumerate() {
            let Some(mutations) = by_chunk.remove(&index) else {
                next.push(Arc::clone(chunk));
                continue;
            };
            let mut items = chunk.to_vec();
            for (id, replacement) in mutations {
                match items.binary_search_by(|item| item.id.cmp(id)) {
                    Ok(position) => {
                        if let Some(replacement) = replacement {
                            items[position] = Arc::clone(replacement);
                        } else {
                            items.remove(position);
                        }
                    }
                    Err(position) => {
                        if let Some(replacement) = replacement {
                            items.insert(position, Arc::clone(replacement));
                        }
                    }
                }
            }
            Self::push_split(&mut next, items);
        }
        if let Some(mutations) = by_chunk.remove(&self.chunks.len()) {
            let items = mutations
                .into_values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>();
            Self::push_split(&mut next, items);
        }
        debug_assert!(by_chunk.is_empty());

        // Deletes can leave tiny neighboring groups. Merge them without
        // touching the other groups or the PreparedItems they share.
        let mut merged: Vec<Arc<[Arc<PreparedItem>]>> = Vec::with_capacity(next.len());
        for chunk in next {
            if let Some(previous) = merged.last_mut()
                && (previous.len() < ITEM_CHUNK_TARGET / 2 || chunk.len() < ITEM_CHUNK_TARGET / 2)
                && previous.len() + chunk.len() <= ITEM_CHUNK_MAX
            {
                let mut joined = previous.iter().cloned().collect::<Vec<_>>();
                joined.extend(chunk.iter().cloned());
                *previous = Arc::from(joined);
            } else {
                merged.push(chunk);
            }
        }
        let len = merged.iter().map(|chunk| chunk.len()).sum();
        Self {
            chunks: merged,
            len,
        }
    }

    pub(crate) fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.chunks.capacity() * std::mem::size_of::<Arc<[Arc<PreparedItem>]>>()
            + self
                .chunks
                .iter()
                .map(|chunk| chunk.len() * std::mem::size_of::<Arc<PreparedItem>>())
                .sum::<usize>()
    }

    fn pair_payload_bytes(&self, next: &Self) -> usize {
        let mut previous_index = 0;
        let mut next_index = 0;
        let mut shared_bytes = 0;
        while previous_index < self.chunks.len() && next_index < next.chunks.len() {
            let previous = &self.chunks[previous_index];
            let current = &next.chunks[next_index];
            match previous
                .last()
                .expect("candidate group is nonempty")
                .id
                .cmp(&current.last().expect("candidate group is nonempty").id)
            {
                std::cmp::Ordering::Less => previous_index += 1,
                std::cmp::Ordering::Greater => next_index += 1,
                std::cmp::Ordering::Equal => {
                    if Arc::ptr_eq(previous, current) {
                        shared_bytes += previous.len() * std::mem::size_of::<Arc<PreparedItem>>();
                    }
                    previous_index += 1;
                    next_index += 1;
                }
            }
        }
        self.payload_bytes() + next.payload_bytes() - shared_bytes
    }
}

#[derive(Debug, Default)]
pub(crate) struct Store {
    sources: BTreeMap<SourceId, SourceRecord>,
    items: BTreeMap<ItemId, Arc<PreparedItem>>,
    item_chunks: Arc<ItemChunks>,
    last_item_chunks_pair_payload_bytes: usize,
    parent_representation_interner: ParentRepresentationInterner,
    store_revision: u64,
    item_revision: u64,
    replacement_id: u64,
}

#[derive(Debug, Default)]
pub(crate) struct StoreChange {
    pub revision: StoreRevision,
    pub changed: Vec<Arc<PreparedItem>>,
    pub removed: Vec<ItemId>,
    /// Previously visible versions that this change replaced or removed.
    pub retired: Vec<Arc<PreparedItem>>,
}

impl Store {
    pub fn create_source(&mut self, id: SourceId) -> Result<ProducerEpoch, StoreError> {
        if self.sources.contains_key(&id) {
            return Err(StoreError::SourceExists(id));
        }
        let epoch = ProducerEpoch::new(0);
        self.sources.insert(
            id,
            SourceRecord {
                epoch,
                state: SourceState::Loading,
                representation_state: RepresentationState::Disabled,
                representation_provider: None,
                ever_had_provider: false,
                replacement: None,
            },
        );
        self.bump_store_revision();
        Ok(epoch)
    }

    pub fn advance_epoch(&mut self, source: &SourceId) -> Result<ProducerEpoch, StoreError> {
        let record = self
            .sources
            .get_mut(source)
            .ok_or_else(|| StoreError::UnknownSource(source.clone()))?;
        record.epoch = ProducerEpoch::new(record.epoch.get().wrapping_add(1));
        record.replacement = None;
        record.representation_state = RepresentationState::Disabled;
        record.representation_provider = None;
        let next_epoch = record.epoch;
        self.bump_store_revision();
        Ok(next_epoch)
    }

    pub fn current_epoch(&self, source: &SourceId) -> Result<ProducerEpoch, StoreError> {
        self.sources
            .get(source)
            .map(|record| record.epoch)
            .ok_or_else(|| StoreError::UnknownSource(source.clone()))
    }

    pub fn apply_batch_with_limits(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        replacement_id: Option<u64>,
        batch: Batch,
        normalization: Normalization,
        limits: StoreLimits,
    ) -> Result<StoreChange, StoreError> {
        self.check_epoch(source, epoch)?;
        let atomic_target = self.mutation_target_is_atomic(source, replacement_id)?;
        let active_provider = self.sources[source].representation_provider.clone();
        let ever_had_provider = self.sources[source].ever_had_provider;
        let mutations = batch.into_mutations();
        if mutations.len() > limits.max_batch_mutations {
            return Err(StoreError::BatchTooLarge {
                limit: limits.max_batch_mutations,
                actual: mutations.len(),
            });
        }
        let mut seen = BTreeSet::<&OsStr>::new();
        for mutation in &mutations {
            let key = match mutation {
                Mutation::Upsert(item) => item.key(),
                Mutation::Remove(key) => key.as_os_str(),
            };
            if !seen.insert(key) {
                return Err(StoreError::DuplicateMutation(
                    key.to_string_lossy().into_owned(),
                ));
            }
        }
        for mutation in &mutations {
            if let Mutation::Upsert(item) = mutation {
                validate_input(item, limits)?;
            }
        }

        let mut prepared = Vec::with_capacity(mutations.len());
        for mutation in mutations {
            match mutation {
                Mutation::Upsert(item) => {
                    let revision = ItemRevision::new(self.next_item_revision());
                    prepared.push(PreparedMutation::Upsert(Arc::new(
                        PreparedItem::from_input(
                            source,
                            item,
                            revision,
                            normalization,
                            active_provider.as_ref(),
                            ever_had_provider,
                            &mut self.parent_representation_interner,
                        ),
                    )));
                }
                Mutation::Remove(key) => {
                    prepared.push(PreparedMutation::Remove(ItemId::new(source.clone(), key)));
                }
            }
        }

        if atomic_target {
            let replacement = self
                .sources
                .get_mut(source)
                .expect("source checked")
                .replacement
                .as_mut()
                .expect("replacement checked");
            for mutation in prepared {
                match mutation {
                    PreparedMutation::Upsert(item) => {
                        replacement.staging.insert(item.id.clone(), item);
                    }
                    PreparedMutation::Remove(id) => {
                        replacement.staging.remove(&id);
                    }
                }
            }
            Ok(StoreChange {
                revision: StoreRevision::new(self.store_revision),
                ..StoreChange::default()
            })
        } else {
            Ok(self.apply_visible(prepared))
        }
    }

    #[cfg(test)]
    pub fn apply_batch(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        replacement_id: Option<u64>,
        batch: Batch,
        normalization: Normalization,
    ) -> Result<StoreChange, StoreError> {
        self.apply_batch_with_limits(
            source,
            epoch,
            replacement_id,
            batch,
            normalization,
            StoreLimits::default(),
        )
    }

    pub fn begin_replace(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        mode: ReplaceMode,
    ) -> Result<(u64, ProducerEpoch, StoreChange), StoreError> {
        self.check_epoch(source, epoch)?;
        if self.sources[source].replacement.is_some() {
            return Err(StoreError::ReplaceInProgress);
        }
        let next_epoch = ProducerEpoch::new(epoch.get().wrapping_add(1));
        self.replacement_id = self.replacement_id.wrapping_add(1);
        let id = self.replacement_id;
        let mut change = StoreChange {
            revision: StoreRevision::new(self.store_revision),
            ..StoreChange::default()
        };
        if mode == ReplaceMode::Live {
            let ids = self
                .items
                .keys()
                .filter(|item| item.source() == source)
                .cloned()
                .collect::<Vec<_>>();
            for item in ids {
                if let Some(old) = self.items.remove(&item) {
                    retire(&mut change.retired, old);
                }
                change.removed.push(item);
            }
            if !change.removed.is_empty() {
                change.revision = self.bump_store_revision();
            }
        }
        let record = self.sources.get_mut(source).expect("checked source");
        record.epoch = next_epoch;
        record.representation_state = RepresentationState::Disabled;
        record.representation_provider = None;
        record.replacement = Some(Replacement {
            id,
            mode,
            staging: BTreeMap::new(),
        });
        if mode == ReplaceMode::Atomic {
            // The old originals remain visible until commit, but readings from
            // the previous provider must not outlive its disabled identity.
            let stripped = self.clear_source_representations(source);
            change.changed.extend(stripped.changed);
            change.retired.extend(stripped.retired);
        } else {
            self.refresh_item_chunks(&change);
        }
        change.revision = self.bump_store_revision();
        Ok((id, next_epoch, change))
    }

    pub fn commit_replace(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        replacement_id: u64,
    ) -> Result<StoreChange, StoreError> {
        self.check_epoch(source, epoch)?;
        let replacement = self.take_replacement(source, replacement_id)?;
        if replacement.mode == ReplaceMode::Live {
            return Ok(StoreChange {
                revision: StoreRevision::new(self.store_revision),
                ..StoreChange::default()
            });
        }

        let mut removed = Vec::new();
        let mut retired = Vec::new();
        self.items.retain(|id, item| {
            let retain = id.source() != source || replacement.staging.contains_key(id);
            if !retain {
                removed.push(id.clone());
                retire(&mut retired, Arc::clone(item));
            }
            retain
        });
        let active_provider = self.sources[source].representation_provider.clone();
        let ever_had_provider = self.sources[source].ever_had_provider;
        let changed = replacement
            .staging
            .into_values()
            .map(|item| {
                if !ever_had_provider {
                    return item;
                }
                if item.representations.iter().all(|representation| {
                    active_provider
                        .as_ref()
                        .is_some_and(|provider| &representation.provider == provider)
                }) {
                    return item;
                }
                // A producer can stage another provider's expression after a
                // switch. Keep its original fields, but never publish the stale
                // expression as part of the atomic commit.
                let mut filtered = (*item).clone();
                filtered.representations.retain(|entry| {
                    active_provider
                        .as_ref()
                        .is_some_and(|provider| &entry.provider == provider)
                });
                filtered.revision = ItemRevision::new(self.next_item_revision());
                Arc::new(filtered)
            })
            .collect::<Vec<_>>();
        for item in &changed {
            if let Some(old) = self.items.insert(item.id.clone(), Arc::clone(item)) {
                retire(&mut retired, old);
            }
        }
        let revision = if changed.is_empty() && removed.is_empty() {
            StoreRevision::new(self.store_revision)
        } else {
            self.bump_store_revision()
        };
        let change = StoreChange {
            revision,
            changed,
            removed,
            retired,
        };
        self.refresh_item_chunks(&change);
        Ok(change)
    }

    pub fn abort_replace(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        replacement_id: u64,
    ) -> Result<StoreRevision, StoreError> {
        self.check_epoch(source, epoch)?;
        self.take_replacement(source, replacement_id)?;
        Ok(StoreRevision::new(self.store_revision))
    }

    pub fn set_source_state(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        state: SourceState,
    ) -> Result<StoreRevision, StoreError> {
        self.check_epoch(source, epoch)?;
        let record = self.sources.get_mut(source).expect("checked source");
        if matches!(state, SourceState::Failed(_)) {
            record.replacement = None;
        }
        if record.state == state {
            return Ok(StoreRevision::new(self.store_revision));
        }
        record.state = state;
        Ok(self.bump_store_revision())
    }

    pub fn set_representation_state(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        state: RepresentationState,
    ) -> Result<StoreRevision, StoreError> {
        self.check_epoch(source, epoch)?;
        let record = self.sources.get_mut(source).expect("checked source");
        if let Some(provider) = &record.representation_provider {
            let generation = match &state {
                RepresentationState::Disabled => None,
                RepresentationState::Building { generation, .. }
                | RepresentationState::Ready { generation }
                | RepresentationState::Failed { generation, .. } => Some(*generation),
            };
            if generation != Some(provider.generation()) {
                return Err(StoreError::InvalidRepresentation {
                    key: source.as_str().to_owned(),
                    detail: "state generation differs from active provider".to_owned(),
                });
            }
        }
        if record.representation_state == state {
            return Ok(StoreRevision::new(self.store_revision));
        }
        record.representation_state = state;
        Ok(self.bump_store_revision())
    }

    pub fn set_representation_provider(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        provider: ProviderIdentity,
        state: RepresentationState,
    ) -> Result<StoreRevision, StoreError> {
        self.check_epoch(source, epoch)?;
        let generation = match &state {
            RepresentationState::Disabled => None,
            RepresentationState::Building { generation, .. }
            | RepresentationState::Ready { generation }
            | RepresentationState::Failed { generation, .. } => Some(*generation),
        };
        if generation != Some(provider.generation()) {
            return Err(StoreError::InvalidRepresentation {
                key: source.as_str().to_owned(),
                detail: "provider state generation differs from identity".to_owned(),
            });
        }
        let record = self.sources.get_mut(source).expect("checked source");
        if record.representation_provider.as_ref() == Some(&provider)
            && record.representation_state == state
        {
            return Ok(StoreRevision::new(self.store_revision));
        }
        record.representation_provider = Some(provider);
        record.ever_had_provider = true;
        record.representation_state = state;
        Ok(self.bump_store_revision())
    }

    /// Invalidates derived expressions in visible and atomic-staged candidates.
    /// Original fields remain available during an atomic replacement. Sources
    /// that have never registered a provider own their manual expressions and
    /// do not invalidate them merely because a producer epoch changes.
    pub fn clear_source_representations(&mut self, source: &SourceId) -> StoreChange {
        if !self
            .sources
            .get(source)
            .is_some_and(|record| record.ever_had_provider)
        {
            return StoreChange {
                revision: StoreRevision::new(self.store_revision),
                ..StoreChange::default()
            };
        }
        let ids = self
            .items
            .iter()
            .filter(|(id, item)| id.source() == source && !item.representations.is_empty())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        let mut changed = Vec::with_capacity(ids.len());
        let mut retired = Vec::with_capacity(ids.len());
        for id in ids {
            let revision = ItemRevision::new(self.next_item_revision());
            let current = self.items.get(&id).expect("IDs retained by single writer");
            let mut stripped = (**current).clone();
            stripped.revision = revision;
            stripped.representations.clear();
            let stripped = Arc::new(stripped);
            if let Some(old) = self.items.insert(id, Arc::clone(&stripped)) {
                retire(&mut retired, old);
            }
            changed.push(stripped);
        }
        let staged_ids = self
            .sources
            .get(source)
            .and_then(|record| record.replacement.as_ref())
            .map(|replacement| {
                replacement
                    .staging
                    .iter()
                    .filter(|(_, item)| !item.representations.is_empty())
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for id in staged_ids {
            let revision = ItemRevision::new(self.next_item_revision());
            let replacement = self
                .sources
                .get_mut(source)
                .and_then(|record| record.replacement.as_mut())
                .expect("staging IDs retained by single writer");
            let current = replacement
                .staging
                .get(&id)
                .expect("staging IDs retained by single writer");
            let mut stripped = (**current).clone();
            stripped.revision = revision;
            stripped.representations.clear();
            replacement.staging.insert(id, Arc::new(stripped));
        }
        let revision = if changed.is_empty() {
            StoreRevision::new(self.store_revision)
        } else {
            self.bump_store_revision()
        };
        let change = StoreChange {
            revision,
            changed,
            removed: Vec::new(),
            retired,
        };
        self.refresh_item_chunks(&change);
        change
    }

    pub fn representation_provider(&self, source: &SourceId) -> Option<&ProviderIdentity> {
        self.sources.get(source)?.representation_provider.as_ref()
    }

    pub fn set_representation_state_if_provider(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        provider: &ProviderIdentity,
        state: RepresentationState,
    ) -> Result<bool, StoreError> {
        if self.current_epoch(source)? != epoch
            || self.representation_provider(source) != Some(provider)
        {
            return Ok(false);
        }
        let new_generation = match &state {
            RepresentationState::Disabled => None,
            RepresentationState::Building { generation, .. }
            | RepresentationState::Ready { generation }
            | RepresentationState::Failed { generation, .. } => Some(*generation),
        };
        if new_generation != Some(provider.generation()) {
            return Ok(false);
        }
        self.set_representation_state(source, epoch, state)
            .map(|_| true)
    }

    pub fn apply_if_revision(
        &mut self,
        source: &SourceId,
        epoch: ProducerEpoch,
        expected: ItemRevision,
        item: Item,
        normalization: Normalization,
        limits: StoreLimits,
    ) -> Result<StoreChange, StoreError> {
        self.check_epoch(source, epoch)?;
        let id = ItemId::new(source.clone(), item.key().to_os_string());
        let current = self.items.get(&id).map(|item| item.revision);
        if current != Some(expected) {
            return Err(StoreError::StaleItemRevision {
                id,
                actual: expected,
                current,
            });
        }
        self.apply_batch_with_limits(
            source,
            epoch,
            None,
            Batch::new().upsert(item),
            normalization,
            limits,
        )
    }

    pub fn items_snapshot(&self) -> Arc<ItemChunks> {
        Arc::clone(&self.item_chunks)
    }

    pub fn get(&self, id: &ItemId) -> Option<&Arc<PreparedItem>> {
        self.items.get(id)
    }

    pub(crate) fn source_status(
        &self,
        source: &SourceId,
    ) -> Option<(&SourceState, &RepresentationState)> {
        self.sources
            .get(source)
            .map(|record| (&record.state, &record.representation_state))
    }

    pub(crate) fn items(&self) -> impl Iterator<Item = &Arc<PreparedItem>> {
        self.items.values()
    }

    /// Rebuilds an original candidate for enrichment without copying normalized data.
    pub fn rehydrate(&self, id: &ItemId) -> Option<Item> {
        let prepared = self.items.get(id)?;
        let mut item = Item::new(id.key().to_os_string()).rank_hint(prepared.rank_hint);
        for field in &prepared.fields {
            item = item.field_values(
                field.id.as_str(),
                field.values.iter().map(|value| value.original().to_owned()),
            );
        }
        Some(item)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Known retained payloads only. `Arc` candidates shared with other
    /// structures and Atomic staging are counted once by allocation identity.
    pub(crate) fn memory_diagnostics(&self) -> MemoryDiagnostics {
        let mut memory = MemoryDiagnostics {
            corpus_items: self.items.len(),
            corpus_header_payload_bytes: std::mem::size_of::<Self>()
                + self.sources.len() * std::mem::size_of::<(SourceId, SourceRecord)>()
                + self.items.len() * std::mem::size_of::<(ItemId, Arc<PreparedItem>)>(),
            ..MemoryDiagnostics::default()
        };
        memory.candidate_order_payload_bytes = self.item_chunks.payload_bytes();
        memory.candidate_order_last_update_pair_payload_bytes =
            self.last_item_chunks_pair_payload_bytes;
        memory.cache_entry_payload_bytes += self
            .parent_representation_interner
            .retained_payload_lower_bound();
        memory.parent_representation_intern_hits = self.parent_representation_interner.hits;
        memory.parent_representation_intern_misses = self.parent_representation_interner.misses;
        memory.parent_representation_intern_evictions =
            self.parent_representation_interner.evictions;
        let mut counted = BTreeSet::<usize>::new();
        let mut counted_representations = HashSet::<usize>::new();
        let mut counted_text_storages = HashSet::<usize>::new();
        for item in self.items.values() {
            if counted.insert(Arc::as_ptr(item) as usize) {
                add_prepared_item_memory(
                    item,
                    &mut memory,
                    &mut counted_representations,
                    &mut counted_text_storages,
                );
            }
        }
        for (id, source) in &self.sources {
            memory.item_key_payload_bytes += id.as_str().len();
            if let SourceState::Failed(detail) = &source.state {
                memory.corpus_header_payload_bytes += detail.capacity();
            }
            if let RepresentationState::Failed { detail, .. } = &source.representation_state {
                memory.corpus_header_payload_bytes += detail.capacity();
            }
            if let Some(provider) = &source.representation_provider {
                memory.corpus_header_payload_bytes +=
                    provider.name().len() + provider.version().len();
            }
            if let Some(replacement) = &source.replacement {
                memory.staged_items += replacement.staging.len();
                memory.corpus_header_payload_bytes +=
                    replacement.staging.len() * std::mem::size_of::<(ItemId, Arc<PreparedItem>)>();
                for item in replacement.staging.values() {
                    if counted.insert(Arc::as_ptr(item) as usize) {
                        add_prepared_item_memory(
                            item,
                            &mut memory,
                            &mut counted_representations,
                            &mut counted_text_storages,
                        );
                    }
                }
            }
        }
        memory
    }

    pub fn revision(&self) -> StoreRevision {
        StoreRevision::new(self.store_revision)
    }

    pub fn source_states(&self) -> Vec<(SourceId, SourceState)> {
        self.sources
            .iter()
            .map(|(id, source)| (id.clone(), source.state.clone()))
            .collect()
    }

    pub fn representation_states(&self) -> Vec<(SourceId, RepresentationState)> {
        self.sources
            .iter()
            .map(|(id, source)| (id.clone(), source.representation_state.clone()))
            .collect()
    }

    pub fn validate(&self, id: &ItemId, revision: ItemRevision) -> bool {
        self.items
            .get(id)
            .is_some_and(|item| item.revision == revision)
    }

    fn check_epoch(&self, source: &SourceId, epoch: ProducerEpoch) -> Result<(), StoreError> {
        let current = self.current_epoch(source)?;
        if epoch == current {
            Ok(())
        } else {
            Err(StoreError::StaleEpoch {
                actual: epoch,
                current,
            })
        }
    }

    fn mutation_target_is_atomic(
        &self,
        source: &SourceId,
        replacement_id: Option<u64>,
    ) -> Result<bool, StoreError> {
        let replacement = self
            .sources
            .get(source)
            .expect("source checked before mutation")
            .replacement
            .as_ref();
        match (replacement, replacement_id) {
            (None, None) => Ok(false),
            (None, Some(_)) => Err(StoreError::NoReplacement),
            (Some(_), None) => Err(StoreError::ReplaceInProgress),
            (Some(active), Some(id)) if active.id != id => Err(StoreError::StaleReplacement),
            (Some(active), Some(_)) => Ok(active.mode == ReplaceMode::Atomic),
        }
    }

    fn apply_visible(&mut self, mutations: Vec<PreparedMutation>) -> StoreChange {
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        let mut retired = Vec::new();
        for mutation in mutations {
            match mutation {
                PreparedMutation::Upsert(item) => {
                    if let Some(old) = self.items.insert(item.id.clone(), Arc::clone(&item)) {
                        retire(&mut retired, old);
                    }
                    changed.push(item);
                }
                PreparedMutation::Remove(id) => {
                    if let Some(old) = self.items.remove(&id) {
                        retire(&mut retired, old);
                        removed.push(id);
                    }
                }
            }
        }
        let revision = if changed.is_empty() && removed.is_empty() {
            StoreRevision::new(self.store_revision)
        } else {
            self.bump_store_revision()
        };
        let change = StoreChange {
            revision,
            changed,
            removed,
            retired,
        };
        self.refresh_item_chunks(&change);
        change
    }

    fn refresh_item_chunks(&mut self, change: &StoreChange) {
        let touched = change.changed.len() + change.removed.len();
        if touched == 0 {
            return;
        }
        let previous = Arc::clone(&self.item_chunks);
        if touched > ITEM_CHUNK_MAX * 4 && touched > self.items.len() / 4 {
            // Atomic replacements and provider-wide invalidation touch many
            // groups; rebuild once instead of holding a huge mutation map.
            let mut chunks = Vec::new();
            let mut current = Vec::with_capacity(ITEM_CHUNK_TARGET);
            for item in self.items.values() {
                current.push(Arc::clone(item));
                if current.len() == ITEM_CHUNK_TARGET {
                    chunks.push(Arc::from(std::mem::take(&mut current)));
                }
            }
            if !current.is_empty() {
                chunks.push(Arc::from(current));
            }
            self.item_chunks = Arc::new(ItemChunks {
                chunks,
                len: self.items.len(),
            });
        } else {
            self.item_chunks = Arc::new(self.item_chunks.apply(change));
        }
        self.last_item_chunks_pair_payload_bytes = previous.pair_payload_bytes(&self.item_chunks);
        debug_assert_eq!(self.item_chunks.len, self.items.len());
    }

    fn take_replacement(
        &mut self,
        source: &SourceId,
        replacement_id: u64,
    ) -> Result<Replacement, StoreError> {
        let replacement = self
            .sources
            .get_mut(source)
            .expect("source checked")
            .replacement
            .take()
            .ok_or(StoreError::NoReplacement)?;
        if replacement.id != replacement_id {
            self.sources
                .get_mut(source)
                .expect("source checked")
                .replacement = Some(replacement);
            return Err(StoreError::StaleReplacement);
        }
        Ok(replacement)
    }

    fn next_item_revision(&mut self) -> u64 {
        self.item_revision = self.item_revision.wrapping_add(1);
        self.item_revision
    }

    fn bump_store_revision(&mut self) -> StoreRevision {
        self.store_revision = self.store_revision.wrapping_add(1);
        StoreRevision::new(self.store_revision)
    }
}

fn add_prepared_item_memory(
    item: &PreparedItem,
    memory: &mut MemoryDiagnostics,
    counted_representations: &mut HashSet<usize>,
    counted_text_storages: &mut HashSet<usize>,
) {
    memory.item_key_payload_bytes += item.id.key().as_encoded_bytes().len();
    memory.corpus_header_payload_bytes += std::mem::size_of::<PreparedItem>()
        + item.fields.capacity() * std::mem::size_of::<PreparedField>()
        + item.representations.capacity() * std::mem::size_of::<Arc<PreparedRepresentation>>();
    for field in &item.fields {
        memory.corpus_header_payload_bytes +=
            field.id.as_str().len() + field.values.capacity() * std::mem::size_of::<PreparedText>();
        for value in &field.values {
            add_prepared_text_memory(value, memory, counted_text_storages, false);
        }
    }
    for representation in &item.representations {
        memory.prepared_representations_total += 1;
        if !counted_representations.insert(Arc::as_ptr(representation) as usize) {
            continue;
        }
        memory.prepared_representations_distinct += 1;
        memory.corpus_header_payload_bytes +=
            std::mem::size_of::<PreparedRepresentation>() + 2 * std::mem::size_of::<usize>();
        add_prepared_text_memory(&representation.text, memory, counted_text_storages, true);
        memory.origin_span_capacity_bytes +=
            representation.origins.capacity() * std::mem::size_of::<OriginSpan>();
        if let Some(joint) = &representation.joint {
            memory.corpus_header_payload_bytes += joint.retained_capacity_bytes();
        }
    }
}

fn add_prepared_text_memory(
    text: &PreparedText,
    memory: &mut MemoryDiagnostics,
    counted_text_storages: &mut HashSet<usize>,
    derived: bool,
) {
    memory.prepared_text_views_total += 1;
    if !counted_text_storages.insert(text.storage_id()) {
        return;
    }
    memory.prepared_text_storages_distinct += 1;
    if derived {
        memory.derived_text_capacity_bytes += text.storage_original_capacity();
    } else {
        memory.original_text_capacity_bytes += text.storage_original_capacity();
    }
    memory.prepared_char_capacity_bytes +=
        text.storage_char_capacity() * std::mem::size_of::<PreparedChar>();
    memory.corpus_header_payload_bytes += text.storage_header_bytes();
}

enum PreparedMutation {
    Upsert(Arc<PreparedItem>),
    Remove(ItemId),
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::japanese::LiteralOnly;
    use crate::model::{Coverage, EngineConfig};
    use crate::representation::{Confidence, RepresentationInput};
    use crate::runtime::Engine;

    fn item(key: &str, title: &str) -> Item {
        Item::new(key).field("title", title)
    }

    fn item_with_reading(key: &str, title: &str, provider: &ProviderIdentity) -> Item {
        let reading = "shoukakinaika";
        item(key, title).representation(RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            reading,
            vec![OriginSpan::new(
                FieldId::new("title"),
                0,
                0..title.len(),
                0..reading.len(),
            )],
            provider.clone(),
            Confidence::CERTAIN,
            4,
        ))
    }

    #[test]
    fn overlapping_file_fields_share_one_prepared_text_storage() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let path = "root/000001/project-000001-検索-report.tar.gz";
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new(path)
                        .field("stem", "project-000001-検索-report")
                        .field("name", "project-000001-検索-report.tar.gz")
                        .field("path", path)
                        .field("parent", "000001")
                        .field_values("extension", ["gz", "tar.gz"]),
                ),
                Normalization::default(),
            )
            .expect("file item");

        let prepared = store
            .get(&ItemId::new(source, path))
            .expect("prepared file item");
        let storages = prepared
            .fields
            .iter()
            .flat_map(|field| &field.values)
            .map(PreparedText::storage_id)
            .collect::<HashSet<_>>();
        assert_eq!(storages.len(), 1);
        let memory = store.memory_diagnostics();
        assert_eq!(memory.prepared_text_views_total, 6);
        assert_eq!(memory.prepared_text_storages_distinct, 1);
    }

    #[test]
    fn stored_representation_limit_accepts_sixteen_and_rejects_seventeen() {
        let provider = ProviderIdentity::new("fixture", "v1", 1).expect("provider identity");
        let mut item = item("limit", "x");
        for _ in 0..MAX_REPRESENTATIONS_PER_ITEM {
            item = item.representation(RepresentationInput::new(
                RepresentationKind::Alias,
                "x",
                vec![OriginSpan::new(FieldId::new("title"), 0, 0..1, 0..1)],
                provider.clone(),
                Confidence::CERTAIN,
                0,
            ));
        }
        validate_input(&item, StoreLimits::default()).expect("16 representations fit");
        item = item.representation(RepresentationInput::new(
            RepresentationKind::Alias,
            "x",
            vec![OriginSpan::new(FieldId::new("title"), 0, 0..1, 0..1)],
            provider,
            Confidence::CERTAIN,
            0,
        ));
        assert!(matches!(
            validate_input(&item, StoreLimits::default()),
            Err(StoreError::TooManyRepresentations {
                actual: 17,
                limit: 16,
                ..
            })
        ));
    }

    fn item_with_parent_reading(key: &str, parent: &str, provider: &ProviderIdentity) -> Item {
        let reading = "shoukakinaika";
        Item::new(key)
            .field("parent", parent)
            .field("path", format!("{parent}/{key}"))
            .representation(RepresentationInput::new(
                RepresentationKind::ReadingRomaji,
                reading,
                vec![OriginSpan::new(
                    FieldId::new("parent"),
                    0,
                    0..parent.len(),
                    0..reading.len(),
                )],
                provider.clone(),
                Confidence::CERTAIN,
                4,
            ))
    }

    #[test]
    fn identical_parent_representation_shares_payload_without_mixing_updates_or_versions() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let v1 = ProviderIdentity::new("parent-fixture", "v1", 1).expect("provider v1");
        let v2 = ProviderIdentity::new("parent-fixture", "v2", 2).expect("provider v2");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(item_with_parent_reading("a", "消化器内科", &v1))
                    .upsert(item_with_parent_reading("b", "消化器内科", &v1)),
                Normalization::default(),
            )
            .expect("two parents");
        let a = ItemId::new(source.clone(), "a");
        let b = ItemId::new(source.clone(), "b");
        assert!(Arc::ptr_eq(
            &store.get(&a).expect("a").representations[0],
            &store.get(&b).expect("b").representations[0]
        ));
        let memory = store.memory_diagnostics();
        assert_eq!(
            (
                memory.prepared_representations_total,
                memory.prepared_representations_distinct
            ),
            (2, 1)
        );
        assert_eq!(memory.parent_representation_intern_hits, 1);

        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item_with_parent_reading("b", "消火器内科", &v1)),
                Normalization::default(),
            )
            .expect("different original parent");
        assert!(!Arc::ptr_eq(
            &store.get(&a).expect("a").representations[0],
            &store.get(&b).expect("b").representations[0]
        ));
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item_with_parent_reading("b", "消化器内科", &v2)),
                Normalization::default(),
            )
            .expect("new provider version");
        assert!(!Arc::ptr_eq(
            &store.get(&a).expect("a").representations[0],
            &store.get(&b).expect("b").representations[0]
        ));

        let weak = Arc::downgrade(&store.get(&a).expect("a").representations[0]);
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().remove("a").remove("b"),
                Normalization::default(),
            )
            .expect("delete both");
        assert!(
            weak.upgrade().is_none(),
            "interner must not retain deleted text"
        );
        assert_eq!(store.memory_diagnostics().prepared_representations_total, 0);
    }

    #[test]
    fn parent_interner_checks_full_equality_even_when_hashes_collide_and_rules_change() {
        let mut interner = ParentRepresentationInterner::default();
        let provider = ProviderIdentity::new("fixture", "v1", 1).expect("provider");
        let parent = "消化器内科";
        let input = RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            "shoukakinaika",
            vec![OriginSpan::new(
                FieldId::new("parent"),
                0,
                0..parent.len(),
                0.."shoukakinaika".len(),
            )],
            provider.clone(),
            Confidence::CERTAIN,
            4,
        );
        let normalization = Normalization::default();
        let key = interner
            .hash_builder
            .hash_one((normalization, parent, &input));
        let wrong = Arc::new(PreparedRepresentation::from_input(
            RepresentationInput::new(
                RepresentationKind::ReadingRomaji,
                "wrong",
                vec![OriginSpan::new(
                    FieldId::new("parent"),
                    0,
                    0..parent.len(),
                    0.."wrong".len(),
                )],
                provider,
                Confidence::CERTAIN,
                4,
            ),
            normalization,
            None,
        ));
        interner.entries.insert(
            key,
            vec![ParentInternEntry {
                original_parent: Arc::from(parent),
                representation: Arc::downgrade(&wrong),
            }],
        );
        interner.insertion_order.push_back(key);
        interner.retained_source_bytes = parent.len();
        let prepared_parent = prepare(parent.to_owned(), normalization);
        let prepared = interner.get_or_prepare(input.clone(), &prepared_parent, normalization);
        assert!(!Arc::ptr_eq(&prepared, &wrong));
        assert_eq!(prepared.text.original(), input.text());
        let same = interner.get_or_prepare(input.clone(), &prepared_parent, normalization);
        assert!(Arc::ptr_eq(&prepared, &same));
        let changed_normalization = Normalization {
            kana_equivalent: false,
            ..normalization
        };
        let changed_parent = prepare(parent.to_owned(), changed_normalization);
        let changed = interner.get_or_prepare(input, &changed_parent, changed_normalization);
        assert!(!Arc::ptr_eq(&prepared, &changed));
    }

    #[test]
    fn parent_interner_skips_long_names_and_bounds_retained_source_text() {
        let mut interner = ParentRepresentationInterner::default();
        let provider = ProviderIdentity::new("fixture", "v1", 1).expect("provider");
        let input_for = |parent: &str| {
            RepresentationInput::new(
                RepresentationKind::ReadingRomaji,
                "shoukakinaika",
                vec![OriginSpan::new(
                    FieldId::new("parent"),
                    0,
                    0..parent.len(),
                    0.."shoukakinaika".len(),
                )],
                provider.clone(),
                Confidence::CERTAIN,
                4,
            )
        };
        let long_parent = "x".repeat(MAX_PARENT_INTERN_SOURCE_BYTES + 1);
        let long_prepared = prepare(long_parent.clone(), Normalization::default());
        let first = interner.get_or_prepare(
            input_for(&long_parent),
            &long_prepared,
            Normalization::default(),
        );
        let second = interner.get_or_prepare(
            input_for(&long_parent),
            &long_prepared,
            Normalization::default(),
        );
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.text.original(), "shoukakinaika");
        assert_eq!(interner.retained_source_bytes, 0);
        assert!(interner.entries.is_empty());

        for number in 0..(MAX_PARENT_INTERN_KEYS + 1) {
            let parent = format!("{number:04}-{}", "x".repeat(507));
            assert_eq!(parent.len(), MAX_PARENT_INTERN_SOURCE_BYTES);
            let prepared = prepare(parent.clone(), Normalization::default());
            interner.get_or_prepare(input_for(&parent), &prepared, Normalization::default());
        }
        assert_eq!(interner.entries.len(), MAX_PARENT_INTERN_KEYS);
        assert!(interner.evictions >= 1);
        assert!(interner.retained_source_bytes <= MAX_PARENT_INTERN_RETAINED_SOURCE_BYTES);
    }

    #[test]
    fn candidate_chunks_keep_id_order_and_share_untouched_groups_across_updates() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        for start in (0..3200).step_by(256) {
            let batch = (start..(start + 256).min(3200)).fold(Batch::new(), |batch, index| {
                batch.upsert(item(&format!("item-{index:04}"), "alpha"))
            });
            store
                .apply_batch(&source, epoch, None, batch, Normalization::default())
                .expect("ingest");
        }
        let old = store.items_snapshot();
        assert!(old.chunks.len() >= 3);
        assert!(Arc::ptr_eq(&old, &store.items_snapshot()));
        let middle = old.chunks[1][old.chunks[1].len() / 2].id.clone();
        let old_revision = store.get(&middle).expect("old item").revision;
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item(&middle.key().to_string_lossy(), "xxalpha")),
                Normalization::default(),
            )
            .expect("update middle group");
        let updated = store.items_snapshot();
        assert!(!Arc::ptr_eq(&old, &updated));
        assert!(Arc::ptr_eq(&old.chunks[0], &updated.chunks[0]));
        assert!(Arc::ptr_eq(
            old.chunks.last().expect("old tail"),
            updated.chunks.last().expect("new tail")
        ));
        assert_ne!(store.get(&middle).expect("new item").revision, old_revision);
        assert_eq!(
            old.chunks[1]
                .iter()
                .find(|item| item.id == middle)
                .expect("old group keeps item")
                .revision,
            old_revision
        );
        assert!(
            store.last_item_chunks_pair_payload_bytes
                < old.payload_bytes() + updated.payload_bytes(),
            "shared groups should not be counted twice"
        );

        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .remove("item-0512")
                    .upsert(item("item-0511a", "alpha")),
                Normalization::default(),
            )
            .expect("delete and insert across an ID boundary");
        let current = store.items_snapshot();
        let grouped = current
            .chunks
            .iter()
            .flat_map(|chunk| chunk.iter().map(|item| (&item.id, item.revision)))
            .collect::<Vec<_>>();
        let oracle = store
            .items
            .iter()
            .map(|(id, item)| (id, item.revision))
            .collect::<Vec<_>>();
        assert_eq!(grouped, oracle);

        let (replace_id, next_epoch, _) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin atomic replace");
        store
            .apply_batch(
                &source,
                next_epoch,
                Some(replace_id),
                Batch::new().upsert(item("replacement", "replacement")),
                Normalization::default(),
            )
            .expect("stage replacement");
        assert!(Arc::ptr_eq(&current, &store.items_snapshot()));
        store
            .commit_replace(&source, next_epoch, replace_id)
            .expect("commit replacement");
        assert_eq!(store.items_snapshot().len, 1);
        assert_eq!(current.len, 3200);
        assert_eq!(old.len, 3200);
    }

    #[test]
    fn item_versions_are_retired_exactly_when_they_stop_being_visible() {
        fn check(store: &Store, seen: &mut Vec<Arc<PreparedItem>>) {
            for item in store.items() {
                if !seen.iter().any(|known| known.revision == item.revision) {
                    seen.push(Arc::clone(item));
                }
            }
            for item in seen.iter() {
                let visible = store
                    .get(&item.id)
                    .is_some_and(|current| current.revision == item.revision);
                assert_eq!(item.is_retired(), !visible, "{}", item.id);
            }
        }
        fn apply(
            store: &mut Store,
            source: &SourceId,
            epoch: ProducerEpoch,
            replacement: Option<u64>,
            batch: Batch,
        ) -> StoreChange {
            store
                .apply_batch(source, epoch, replacement, batch, Normalization::default())
                .expect("batch")
        }

        let mut store = Store::default();
        let mut seen = Vec::new();
        let source = SourceId::new("files");
        let other = SourceId::new("other");
        let epoch = store.create_source(source.clone()).expect("source");
        let other_epoch = store.create_source(other.clone()).expect("other source");
        let provider = ProviderIdentity::new("fixture", "1", 1).expect("provider");
        let next_provider = ProviderIdentity::new("fixture", "1", 2).expect("next provider");
        let batch = Batch::new().upsert(item("kept", "kept"));
        apply(&mut store, &other, other_epoch, None, batch);
        let batch = Batch::new()
            .upsert(item_with_reading("a", "消化器内科", &provider))
            .upsert(item("b", "b"))
            .upsert(item("c", "c"));
        apply(&mut store, &source, epoch, None, batch);
        check(&store, &mut seen);

        let batch = Batch::new().upsert(item("b", "b2")).remove("c");
        assert_eq!(
            apply(&mut store, &source, epoch, None, batch).retired.len(),
            2
        );
        check(&store, &mut seen);

        store
            .set_representation_provider(
                &source,
                epoch,
                next_provider,
                RepresentationState::Ready { generation: 2 },
            )
            .expect("switch provider");
        assert_eq!(store.clear_source_representations(&source).retired.len(), 1);
        check(&store, &mut seen);

        let (live, epoch, change) = store
            .begin_replace(&source, epoch, ReplaceMode::Live)
            .expect("live replacement");
        assert_eq!(change.retired.len(), 2);
        check(&store, &mut seen);
        let batch = Batch::new().upsert(item("a", "a3")).upsert(item("d", "d"));
        apply(&mut store, &source, epoch, Some(live), batch);
        check(&store, &mut seen);
        store
            .commit_replace(&source, epoch, live)
            .expect("commit live");
        check(&store, &mut seen);

        store
            .set_representation_provider(
                &source,
                epoch,
                provider.clone(),
                RepresentationState::Ready { generation: 1 },
            )
            .expect("provider");
        let batch = Batch::new().upsert(item_with_reading("e", "消化器内科", &provider));
        apply(&mut store, &source, epoch, None, batch);
        check(&store, &mut seen);
        let (atomic, epoch, change) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("atomic replacement");
        assert_eq!(change.retired.len(), 1);
        check(&store, &mut seen);
        let batch = Batch::new().upsert(item("a", "a4")).upsert(item("f", "f"));
        apply(&mut store, &source, epoch, Some(atomic), batch);
        check(&store, &mut seen);
        let change = store
            .commit_replace(&source, epoch, atomic)
            .expect("commit atomic");
        assert_eq!(change.retired.len(), 3);
        check(&store, &mut seen);
    }

    #[test]
    fn batch_is_atomic_on_validation_error() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let result = store.apply_batch(
            &source,
            epoch,
            None,
            Batch::new()
                .upsert(item("ok", "ok"))
                .upsert(Item::new("bad")),
            Normalization::default(),
        );
        assert!(matches!(result, Err(StoreError::NoFields { .. })));
        assert_eq!(store.len(), 0);
        assert_eq!(store.revision().get(), 1);
    }

    #[test]
    fn stale_epoch_cannot_mutate() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let stale = store.create_source(source.clone()).expect("source");
        let current = store.advance_epoch(&source).expect("epoch");
        assert_ne!(stale, current);
        assert!(matches!(
            store.apply_batch(
                &source,
                stale,
                None,
                Batch::new().upsert(item("a", "a")),
                Normalization::default(),
            ),
            Err(StoreError::StaleEpoch { .. })
        ));
    }

    #[test]
    fn atomic_replace_preserves_old_until_commit_and_abort() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item("old", "old")),
                Normalization::default(),
            )
            .expect("upsert");
        let (replacement, replacement_epoch, _) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin");
        store
            .apply_batch(
                &source,
                replacement_epoch,
                Some(replacement),
                Batch::new().upsert(item("new", "new")),
                Normalization::default(),
            )
            .expect("stage");
        assert!(store.get(&ItemId::new(source.clone(), "old")).is_some());
        assert!(store.get(&ItemId::new(source.clone(), "new")).is_none());
        store
            .commit_replace(&source, replacement_epoch, replacement)
            .expect("commit");
        assert!(store.get(&ItemId::new(source.clone(), "old")).is_none());
        assert!(store.get(&ItemId::new(source, "new")).is_some());
    }

    #[test]
    fn provider_switch_strips_atomic_staging_before_commit() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let old = ProviderIdentity::new("fixture", "1", 1).expect("old provider");
        let new = ProviderIdentity::new("fixture", "1", 2).expect("new provider");
        store
            .set_representation_provider(
                &source,
                epoch,
                old.clone(),
                RepresentationState::Ready { generation: 1 },
            )
            .expect("register old provider");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item_with_reading("old", "消化器内科", &old)),
                Normalization::default(),
            )
            .expect("old visible candidate");
        let (replacement, next_epoch, change) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin atomic replacement");
        assert_eq!(change.changed.len(), 1, "old visible reading invalidated");
        assert!(
            store
                .get(&ItemId::new(source.clone(), "old"))
                .expect("old original remains visible")
                .representations
                .is_empty()
        );
        store
            .set_representation_provider(
                &source,
                next_epoch,
                old.clone(),
                RepresentationState::Ready { generation: 1 },
            )
            .expect("register old provider during replacement");
        store
            .apply_batch(
                &source,
                next_epoch,
                Some(replacement),
                Batch::new().upsert(item_with_reading("new", "消化器内科", &old)),
                Normalization::default(),
            )
            .expect("stage old provider reading");
        assert_eq!(
            store.sources[&source]
                .replacement
                .as_ref()
                .expect("active replacement")
                .staging[&ItemId::new(source.clone(), "new")]
                .representations
                .len(),
            1,
            "old-provider expression was genuinely staged before the switch"
        );
        store
            .set_representation_provider(
                &source,
                next_epoch,
                new,
                RepresentationState::Ready { generation: 2 },
            )
            .expect("switch provider");
        store.clear_source_representations(&source);
        let change = store
            .commit_replace(&source, next_epoch, replacement)
            .expect("commit replacement");
        assert_eq!(change.changed.len(), 1);
        assert_eq!(change.removed, vec![ItemId::new(source.clone(), "old")]);
        assert!(change.changed[0].representations.is_empty());
        assert!(
            store
                .get(&ItemId::new(source, "new"))
                .expect("new original is visible")
                .representations
                .is_empty()
        );
    }

    #[test]
    fn unmanaged_manual_reading_survives_epoch_and_atomic_begin() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let manual = ProviderIdentity::new("manual", "1", 1).expect("manual identity");
        let old_id = ItemId::new(source.clone(), "old");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item_with_reading("old", "消化器内科", &manual)),
                Normalization::default(),
            )
            .expect("manual old candidate");
        let old = Arc::clone(store.get(&old_id).expect("old candidate"));
        assert_eq!(old.representations.len(), 1);

        let epoch = store
            .advance_epoch(&source)
            .expect("advance unmanaged epoch");
        assert!(
            store
                .clear_source_representations(&source)
                .changed
                .is_empty()
        );
        assert!(Arc::ptr_eq(
            store.get(&old_id).expect("old after epoch"),
            &old
        ));
        let (replacement, replacement_epoch, change) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin atomic replacement");
        assert!(change.changed.is_empty(), "old manual expression remains");
        assert!(Arc::ptr_eq(
            store.get(&old_id).expect("old during replace"),
            &old
        ));
        store
            .apply_batch(
                &source,
                replacement_epoch,
                Some(replacement),
                Batch::new().upsert(item("new", "別の診療科")),
                Normalization::default(),
            )
            .expect("stage replacement");
        assert_eq!(
            store
                .get(&old_id)
                .expect("old until commit")
                .representations
                .len(),
            1
        );
        let change = store
            .commit_replace(&source, replacement_epoch, replacement)
            .expect("commit replacement");
        assert_eq!(change.removed, vec![old_id.clone()]);
        assert!(store.get(&old_id).is_none());
        assert!(store.get(&ItemId::new(source, "new")).is_some());
    }

    #[test]
    fn unmanaged_manual_reading_remains_searchable_until_atomic_commit() {
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source("files").expect("source");
        source.set_state(SourceState::Ready).expect("source ready");
        let manual = ProviderIdentity::new("manual", "1", 1).expect("manual identity");
        let old_id = ItemId::new(source.id().clone(), "old");
        source
            .upsert(item_with_reading("old", "消化器内科", &manual))
            .expect("manual old candidate");
        engine.set_query("shoukakinaika").expect("query reading");
        let wait = |predicate: &dyn Fn(&crate::model::Snapshot) -> bool| {
            let subscription = engine.subscribe().expect("subscribe");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let snapshot = engine.latest_snapshot().expect("snapshot");
                if predicate(&snapshot) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "search snapshot did not converge"
                );
                subscription
                    .recv_timeout(Duration::from_millis(50))
                    .expect("snapshot update");
            }
        };
        wait(&|snapshot| {
            snapshot.coverage() == Coverage::Complete
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id() == &old_id)
        });

        let before_replace = engine
            .latest_snapshot()
            .expect("pre-replacement snapshot")
            .store_revision();
        let replacement = source
            .begin_replace(ReplaceMode::Atomic)
            .expect("begin replace");
        replacement
            .upsert(item("new", "別の診療科"))
            .expect("stage new item");
        wait(&|snapshot| {
            snapshot.store_revision() > before_replace
                && snapshot.coverage() == Coverage::Complete
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id() == &old_id)
        });
        replacement.commit().expect("commit replace");
        wait(&|snapshot| {
            snapshot.coverage() == Coverage::Complete
                && snapshot.known_items() == 1
                && snapshot
                    .results()
                    .iter()
                    .all(|result| result.item_id() != &old_id)
        });
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn atomic_commit_discards_expression_staged_after_provider_switch() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let old = ProviderIdentity::new("fixture", "1", 1).expect("old provider");
        let new = ProviderIdentity::new("fixture", "1", 2).expect("new provider");
        let (replacement, next_epoch, _) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin atomic replacement");
        store
            .set_representation_provider(
                &source,
                next_epoch,
                new,
                RepresentationState::Ready { generation: 2 },
            )
            .expect("new provider");
        store
            .apply_batch(
                &source,
                next_epoch,
                Some(replacement),
                Batch::new().upsert(item_with_reading("new", "消化器内科", &old)),
                Normalization::default(),
            )
            .expect("stage another provider's expression");
        let change = store
            .commit_replace(&source, next_epoch, replacement)
            .expect("commit replacement");
        assert_eq!(change.changed.len(), 1);
        assert!(change.changed[0].representations.is_empty());
    }

    #[test]
    fn managed_source_upsert_strips_other_provider_but_unmanaged_fixture_accepts_it() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let old = ProviderIdentity::new("fixture", "1", 1).expect("old provider");
        let new = ProviderIdentity::new("fixture", "1", 2).expect("new provider");
        let candidate = item_with_reading("one", "消化器内科", &old);
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(candidate.clone()),
                Normalization::default(),
            )
            .expect("unmanaged fixture reading");
        assert_eq!(
            store
                .get(&ItemId::new(source.clone(), "one"))
                .expect("unmanaged candidate")
                .representations
                .len(),
            1
        );
        store
            .set_representation_provider(
                &source,
                epoch,
                new,
                RepresentationState::Ready { generation: 2 },
            )
            .expect("register managed provider");
        store.clear_source_representations(&source);
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(candidate),
                Normalization::default(),
            )
            .expect("original still registers");
        let prepared = store
            .get(&ItemId::new(source, "one"))
            .expect("managed candidate");
        assert!(prepared.representations.is_empty());
        assert_eq!(prepared.fields[0].values[0].original(), "消化器内科");
    }

    #[test]
    fn limits_are_checked_before_any_batch_mutation_is_applied() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let limits = StoreLimits {
            max_batch_mutations: 1,
            ..StoreLimits::default()
        };
        let result = store.apply_batch_with_limits(
            &source,
            epoch,
            None,
            Batch::new()
                .upsert(item("one", "one"))
                .upsert(item("two", "two")),
            Normalization::default(),
            limits,
        );
        assert!(matches!(result, Err(StoreError::BatchTooLarge { .. })));
        assert_eq!(store.len(), 0);
        assert_eq!(store.revision().get(), 1);
    }

    #[test]
    fn failed_live_replace_keeps_arrivals_and_ends_the_session() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(item("old", "old")),
                Normalization::default(),
            )
            .expect("old item");
        let (replacement, replacement_epoch, _) = store
            .begin_replace(&source, epoch, ReplaceMode::Live)
            .expect("begin live replacement");
        store
            .apply_batch(
                &source,
                replacement_epoch,
                Some(replacement),
                Batch::new().upsert(item("arrived", "arrived")),
                Normalization::default(),
            )
            .expect("replacement item");
        let before_state = store.revision();
        let failed_revision = store
            .set_source_state(
                &source,
                replacement_epoch,
                SourceState::Failed("offline".to_owned()),
            )
            .expect("failed state");
        assert!(failed_revision > before_state);
        store
            .apply_batch(
                &source,
                replacement_epoch,
                None,
                Batch::new().upsert(item("after", "after")),
                Normalization::default(),
            )
            .expect("ordinary updates resume");
        assert!(store.get(&ItemId::new(source.clone(), "arrived")).is_some());
        assert!(store.get(&ItemId::new(source, "after")).is_some());
    }
}
