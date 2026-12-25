//! Per-query evaluation results, keyed by item revision so the coordinator
//! records each result without comparing item IDs.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use crate::model::{ItemId, ItemRevision, Limitation, Score};
use crate::store::{PreparedItem, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Unmatched,
    Matched(Score),
    Error,
}

/// Revisions are sequential integers. std's table takes its control byte from
/// the top 7 bits, so the multiplication has to carry the value up there.
#[derive(Default)]
pub(crate) struct RevisionHasher(u64);

impl Hasher for RevisionHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

pub(crate) fn compare_candidates(
    left: &PreparedItem,
    left_score: Score,
    right: &PreparedItem,
    right_score: Score,
) -> Ordering {
    left_score
        .cmp(&right_score)
        .then_with(|| right.rank_hint.cmp(&left.rank_hint))
        .then_with(|| left.id.cmp(&right.id))
}

struct Leader {
    score: Score,
    item: Arc<PreparedItem>,
}

impl Ord for Leader {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_candidates(&self.item, self.score, &other.item, other.score)
    }
}

impl PartialOrd for Leader {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Leader {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Leader {}

/// `top` always holds the best `top.len()` of all current matches, and every
/// match when `top.len() == matched`. Replaced versions must be removed before
/// their successors are inserted.
pub(crate) struct EvaluationCache {
    entries: HashMap<u64, Outcome, BuildHasherDefault<RevisionHasher>>,
    matched: usize,
    errors: BTreeMap<ItemId, (ItemRevision, Limitation)>,
    top: BTreeSet<Leader>,
    capacity: usize,
}

impl EvaluationCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::default(),
            matched: 0,
            errors: BTreeMap::new(),
            top: BTreeSet::new(),
            capacity,
        }
    }

    pub(crate) fn reset(&mut self, expected_items: usize) {
        self.entries.clear();
        self.entries.reserve(expected_items);
        self.matched = 0;
        self.errors.clear();
        self.top.clear();
    }

    pub(crate) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        while self.top.len() > capacity {
            self.top.pop_last();
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn matched(&self) -> usize {
        self.matched
    }

    pub(crate) fn outcome(&self, item: &PreparedItem) -> Option<Outcome> {
        self.entries.get(&item.revision.get()).copied()
    }

    pub(crate) fn error(&self, id: &ItemId) -> Option<&Limitation> {
        self.errors.get(id).map(|(_, limitation)| limitation)
    }

    /// Limitations of failed evaluations in item ID order.
    pub(crate) fn errors(&self) -> impl Iterator<Item = &Limitation> {
        self.errors.values().map(|(_, limitation)| limitation)
    }

    pub(crate) fn insert(
        &mut self,
        item: &Arc<PreparedItem>,
        result: Result<Option<Score>, Limitation>,
    ) {
        let outcome = match &result {
            Ok(Some(score)) => Outcome::Matched(*score),
            Ok(None) => Outcome::Unmatched,
            Err(_) => Outcome::Error,
        };
        match self.entries.insert(item.revision.get(), outcome) {
            Some(previous) if previous == outcome && result.is_ok() => return,
            Some(previous) => self.forget(item, previous),
            None => {}
        }
        match result {
            Ok(Some(score)) => self.admit(item, score),
            Ok(None) => {}
            Err(limitation) => {
                self.errors
                    .insert(item.id.clone(), (item.revision, limitation));
            }
        }
    }

    fn admit(&mut self, item: &Arc<PreparedItem>, score: Score) {
        // With a match outside `top`, only a key better than the current last
        // one is known to rank above everything outside.
        let complete = self.matched == self.top.len();
        self.matched += 1;
        let admitted = (complete && self.top.len() < self.capacity)
            || self.top.last().is_some_and(|last| {
                compare_candidates(item, score, &last.item, last.score).is_lt()
            });
        if admitted {
            self.top.insert(Leader {
                score,
                item: Arc::clone(item),
            });
            if self.top.len() > self.capacity {
                self.top.pop_last();
            }
        }
    }

    pub(crate) fn remove(&mut self, item: &Arc<PreparedItem>) {
        if let Some(previous) = self.entries.remove(&item.revision.get()) {
            self.forget(item, previous);
        }
    }

    fn forget(&mut self, item: &Arc<PreparedItem>, outcome: Outcome) {
        match outcome {
            Outcome::Matched(score) => {
                self.matched -= 1;
                self.top.remove(&Leader {
                    score,
                    item: Arc::clone(item),
                });
            }
            Outcome::Error => {
                if self
                    .errors
                    .get(&item.id)
                    .is_some_and(|(revision, _)| *revision == item.revision)
                {
                    self.errors.remove(&item.id);
                }
            }
            Outcome::Unmatched => {}
        }
    }

    /// The best matches in rank order; at least `needed` of them when that many
    /// exist and `needed` is within the capacity.
    pub(crate) fn leaders<'a>(
        &'a mut self,
        needed: usize,
        store: &Store,
    ) -> impl Iterator<Item = (&'a Arc<PreparedItem>, Score)> + use<'a> {
        if self.top.len() < needed && self.top.len() < self.matched {
            self.rebuild(store);
        }
        self.top.iter().map(|leader| (&leader.item, leader.score))
    }

    fn rebuild(&mut self, store: &Store) {
        let mut matches = store
            .items()
            .filter_map(|item| match self.outcome(item) {
                Some(Outcome::Matched(score)) => Some((item, score)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if matches.len() > self.capacity {
            matches.select_nth_unstable_by(self.capacity, |left, right| {
                compare_candidates(left.0, left.1, right.0, right.1)
            });
            matches.truncate(self.capacity);
        }
        self.top = matches
            .into_iter()
            .map(|(item, score)| Leader {
                score,
                item: Arc::clone(item),
            })
            .collect();
    }

    pub(crate) fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            // One control byte per slot besides the key and value.
            + self.entries.capacity() * (std::mem::size_of::<(u64, Outcome)>() + 1)
            + self.top.len() * std::mem::size_of::<Leader>()
            + self.errors.len() * std::mem::size_of::<(ItemId, (ItemRevision, Limitation))>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Batch, Item, Normalization, SourceId};

    fn next(state: &mut u64, bound: u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) % bound
    }

    #[test]
    fn leaders_match_a_sorted_model_through_inserts_and_removals() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let mut cache = EvaluationCache::new(4);
        // Key -> (rank hint, evaluation) of the visible version.
        let mut model = BTreeMap::<String, (i64, Option<Result<Option<u32>, ()>>)>::new();
        let mut state = 7;
        let mut capacity = 4;
        for step in 0..6_000 {
            let key = format!("item-{:02}", next(&mut state, 40));
            let id = ItemId::new(source.clone(), key.as_str());
            match next(&mut state, 10) {
                choice @ 0..=2 => {
                    let batch = if choice == 0 {
                        model.remove(&key);
                        Batch::new().remove(key.as_str())
                    } else {
                        let hint = next(&mut state, 3) as i64;
                        model.insert(key.clone(), (hint, None));
                        Batch::new()
                            .upsert(Item::new(key.as_str()).field("title", "x").rank_hint(hint))
                    };
                    let change = store
                        .apply_batch(&source, epoch, None, batch, Normalization::default())
                        .expect("batch");
                    for retired in &change.retired {
                        cache.remove(retired);
                    }
                }
                _ => {
                    if let Some(item) = store.get(&id) {
                        // A version keeps its first result; repeating it must
                        // change nothing.
                        let slot = &mut model.get_mut(&key).expect("modelled").1;
                        let value = *slot.get_or_insert_with(|| match next(&mut state, 8) {
                            0 => Err(()),
                            1 => Ok(None),
                            _ => Ok(Some(next(&mut state, 3) as u32)),
                        });
                        cache.insert(
                            item,
                            value.map(|score| score.map(Score::new)).map_err(|()| {
                                Limitation::ResourceLimit {
                                    detail: key.clone(),
                                }
                            }),
                        );
                    }
                }
            }
            if step % 997 == 0 {
                capacity = if capacity == 4 { 9 } else { 4 };
                cache.set_capacity(capacity);
            }

            let mut expected = model
                .iter()
                .filter_map(|(key, (hint, value))| match value {
                    Some(Ok(Some(score))) => Some((*score, -*hint, key.as_str())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            expected.sort_unstable();
            assert_eq!(cache.matched(), expected.len());
            assert_eq!(
                cache.len(),
                model.values().filter(|(_, value)| value.is_some()).count()
            );
            let failed = cache
                .errors()
                .map(|limitation| match limitation {
                    Limitation::ResourceLimit { detail } => detail.as_str(),
                    Limitation::ExpansionTruncated { .. } => unreachable!(),
                })
                .collect::<Vec<_>>();
            let expected_failed = model
                .iter()
                .filter(|(_, (_, value))| matches!(value, Some(Err(()))))
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>();
            assert_eq!(failed, expected_failed);
            // Reading only sometimes lets removals drain the set in between.
            if next(&mut state, 4) == 0 {
                let needed = 1 + next(&mut state, capacity as u64) as usize;
                let actual = cache
                    .leaders(needed, &store)
                    .map(|(item, score)| (score, item.id.key_utf8().expect("utf-8").to_owned()))
                    .collect::<Vec<_>>();
                assert!(actual.len() >= needed.min(expected.len()), "step {step}");
                assert!(actual.len() <= capacity);
                let prefix = expected
                    .iter()
                    .take(actual.len())
                    .map(|(score, _, key)| (Score::new(*score), (*key).to_owned()))
                    .collect::<Vec<_>>();
                assert_eq!(actual, prefix, "step {step}");
            }
        }
    }
}
