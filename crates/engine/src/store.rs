use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use thiserror::Error;

use crate::model::{
    Batch, FieldId, Item, ItemId, ItemRevision, Mutation, Normalization, ProducerEpoch,
    ReplaceMode, SourceId, SourceState, StoreLimits, StoreRevision,
};
use crate::normalize::{PreparedText, prepare};

#[derive(Debug)]
pub(crate) struct PreparedItem {
    pub id: ItemId,
    pub revision: ItemRevision,
    pub fields: Vec<PreparedField>,
    pub rank_hint: i64,
}

#[derive(Debug)]
pub(crate) struct PreparedField {
    pub id: FieldId,
    pub values: Vec<PreparedText>,
}

impl PreparedItem {
    fn from_input(
        source: &SourceId,
        item: Item,
        revision: ItemRevision,
        normalization: Normalization,
    ) -> Self {
        let (key, fields, rank_hint) = item.into_parts();
        let fields = fields
            .into_iter()
            .map(|field| {
                let (id, values) = field.into_parts();
                PreparedField {
                    id,
                    values: values
                        .into_iter()
                        .map(|value| prepare(value, normalization))
                        .collect(),
                }
            })
            .collect();
        Self {
            id: ItemId::new(source.clone(), key),
            revision,
            fields,
            rank_hint,
        }
    }
}

fn validate_input(item: &Item, limits: StoreLimits) -> Result<(), StoreError> {
    let key = item.key();
    if key.is_empty() {
        return Err(StoreError::EmptyItemKey);
    }
    if key.len() > limits.max_item_key_bytes {
        return Err(StoreError::ItemKeyTooLong {
            limit: limits.max_item_key_bytes,
            actual: key.len(),
        });
    }
    if item.fields().is_empty() {
        return Err(StoreError::NoFields {
            key: key.to_owned(),
        });
    }
    if item.fields().len() > limits.max_fields_per_item {
        return Err(StoreError::TooManyFields {
            key: key.to_owned(),
            limit: limits.max_fields_per_item,
            actual: item.fields().len(),
        });
    }
    let mut seen = BTreeSet::<&FieldId>::new();
    for field in item.fields() {
        if field.id().as_str().len() > limits.max_field_id_bytes {
            return Err(StoreError::FieldIdTooLong {
                key: key.to_owned(),
                limit: limits.max_field_id_bytes,
                actual: field.id().as_str().len(),
            });
        }
        if !seen.insert(field.id()) {
            return Err(StoreError::DuplicateField {
                key: key.to_owned(),
                field: field.id().clone(),
            });
        }
        if field.values().is_empty() {
            return Err(StoreError::NoFieldValues {
                key: key.to_owned(),
                field: field.id().clone(),
            });
        }
        if field.values().len() > limits.max_values_per_field {
            return Err(StoreError::TooManyFieldValues {
                key: key.to_owned(),
                field: field.id().clone(),
                limit: limits.max_values_per_field,
                actual: field.values().len(),
            });
        }
        for value in field.values() {
            let chars = value.chars().count();
            if value.len() > limits.max_value_bytes || chars > limits.max_value_chars {
                return Err(StoreError::FieldValueTooLong {
                    key: key.to_owned(),
                    field: field.id().clone(),
                    byte_limit: limits.max_value_bytes,
                    actual_bytes: value.len(),
                    char_limit: limits.max_value_chars,
                    actual_chars: chars,
                });
            }
        }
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
    replacement: Option<Replacement>,
}

#[derive(Debug)]
struct Replacement {
    id: u64,
    mode: ReplaceMode,
    staging: BTreeMap<ItemId, Arc<PreparedItem>>,
}

#[derive(Debug, Default)]
pub(crate) struct Store {
    sources: BTreeMap<SourceId, SourceRecord>,
    items: BTreeMap<ItemId, Arc<PreparedItem>>,
    store_revision: u64,
    item_revision: u64,
    replacement_id: u64,
}

#[derive(Debug, Default)]
pub(crate) struct StoreChange {
    pub revision: StoreRevision,
    pub changed: Vec<Arc<PreparedItem>>,
    pub removed: Vec<ItemId>,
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
        Ok(record.epoch)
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
        let mutations = batch.into_mutations();
        if mutations.len() > limits.max_batch_mutations {
            return Err(StoreError::BatchTooLarge {
                limit: limits.max_batch_mutations,
                actual: mutations.len(),
            });
        }
        let mut seen = BTreeSet::<&str>::new();
        for mutation in &mutations {
            let key = match mutation {
                Mutation::Upsert(item) => item.key(),
                Mutation::Remove(key) => key,
            };
            if !seen.insert(key) {
                return Err(StoreError::DuplicateMutation(key.to_owned()));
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
                        PreparedItem::from_input(source, item, revision, normalization),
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
                changed: Vec::new(),
                removed: Vec::new(),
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
                self.items.remove(&item);
                change.removed.push(item);
            }
            if !change.removed.is_empty() {
                change.revision = self.bump_store_revision();
            }
        }
        let record = self.sources.get_mut(source).expect("checked source");
        record.epoch = next_epoch;
        record.replacement = Some(Replacement {
            id,
            mode,
            staging: BTreeMap::new(),
        });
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
        self.items.retain(|id, _| {
            let retain = id.source() != source || replacement.staging.contains_key(id);
            if !retain {
                removed.push(id.clone());
            }
            retain
        });
        let changed = replacement.staging.into_values().collect::<Vec<_>>();
        for item in &changed {
            self.items.insert(item.id.clone(), Arc::clone(item));
        }
        let revision = if changed.is_empty() && removed.is_empty() {
            StoreRevision::new(self.store_revision)
        } else {
            self.bump_store_revision()
        };
        Ok(StoreChange {
            revision,
            changed,
            removed,
        })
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

    pub fn items_snapshot(&self) -> Arc<[Arc<PreparedItem>]> {
        self.items.values().map(Arc::clone).collect()
    }

    pub fn get(&self, id: &ItemId) -> Option<&Arc<PreparedItem>> {
        self.items.get(id)
    }

    pub fn len(&self) -> usize {
        self.items.len()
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
        for mutation in mutations {
            match mutation {
                PreparedMutation::Upsert(item) => {
                    self.items.insert(item.id.clone(), Arc::clone(&item));
                    changed.push(item);
                }
                PreparedMutation::Remove(id) => {
                    if self.items.remove(&id).is_some() {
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
        StoreChange {
            revision,
            changed,
            removed,
        }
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

enum PreparedMutation {
    Upsert(Arc<PreparedItem>),
    Remove(ItemId),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, title: &str) -> Item {
        Item::new(key).field("title", title)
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
