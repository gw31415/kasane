//! A mutable first-stage priority index.
//!
//! Its postings are hints, not a completeness filter. The coordinator always
//! schedules the complement after the priority batch, so an omitted path,
//! typo, or long-gap subsequence still reaches the full matcher.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::input_typo::has_leading_consonant_abbreviation;
use crate::model::{ItemId, MemoryDiagnostics};
use crate::normalize::Boundary;
use crate::query::QueryProgram;
use crate::representation::RepresentationKind;
use crate::store::{PreparedItem, StoreChange};

const PRIORITY_LIMIT: usize = 512;
const EXACT_STAGE_LIMIT: usize = 256;
const READING_EXACT_STAGE_LIMIT: usize = 288;
const ALIAS_EXACT_STAGE_LIMIT: usize = 304;
const PREFIX_STAGE_LIMIT: usize = 320;
const READING_PREFIX_STAGE_LIMIT: usize = 352;
const ALIAS_PREFIX_STAGE_LIMIT: usize = 368;
const BOUNDARY_STAGE_LIMIT: usize = 384;
const CONSONANT_STAGE_LIMIT: usize = 416;
const CHARACTER_STAGE_LIMIT: usize = 448;
const MAX_CHARACTER_POSTINGS_PER_ITEM: usize = 16;
const MAX_BIGRAMS_PER_ITEM: usize = 8;
const MAX_TRIGRAMS_PER_ITEM: usize = 8;
const MAX_BOUNDARY_SIGNATURES_PER_ITEM: usize = 4;
const MAX_CONSONANT_SIGNATURES_PER_ITEM: usize = 4;
const MAX_SIGNATURE_CHARS: usize = 32;
const MAX_CONSONANT_SOURCE_BYTES: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct CandidateIndex {
    entries: BTreeMap<ItemId, IndexedEntry>,
    // Store each candidate ID once; postings use compact integer slots.
    slots: Vec<Option<ItemId>>,
    free_slots: Vec<u32>,
    characters: BTreeMap<char, BTreeSet<u32>>,
    original_stems: BTreeMap<String, BTreeSet<u32>>,
    normalized_stems: BTreeMap<String, BTreeSet<u32>>,
    reading_kana: BTreeMap<String, BTreeSet<u32>>,
    reading_romaji: BTreeMap<String, BTreeSet<u32>>,
    aliases: BTreeMap<String, BTreeSet<WeightedSlot>>,
    boundary_signatures: BTreeMap<String, BTreeSet<u32>>,
    consonant_signatures: BTreeMap<String, BTreeSet<u32>>,
    bigrams: BTreeMap<[char; 2], BTreeSet<u32>>,
    trigrams: BTreeMap<[char; 3], BTreeSet<u32>>,
    generation: u64,
}

#[derive(Debug)]
struct IndexedEntry {
    slot: u32,
    characters: BTreeSet<char>,
    original_stems: BTreeSet<String>,
    normalized_stems: BTreeSet<String>,
    reading_kana: BTreeSet<String>,
    reading_romaji: BTreeSet<String>,
    aliases: BTreeSet<(String, u32)>,
    boundary_signatures: BTreeSet<String>,
    consonant_signatures: BTreeSet<String>,
    bigrams: BTreeSet<[char; 2]>,
    trigrams: BTreeSet<[char; 3]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct WeightedSlot {
    cost: u32,
    slot: u32,
}

pub(crate) struct PrioritySelection {
    pub ids: Vec<ItemId>,
    /// Leading exact, reading, prefix, boundary, and consonant candidates.
    /// Runtime publishes when this selective group finishes instead of waiting
    /// for the broader character and n-gram hints that follow it.
    pub publish_len: usize,
}

impl CandidateIndex {
    pub(crate) fn new() -> Self {
        Self {
            generation: 1,
            ..Self::default()
        }
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn add_memory_diagnostics(&self, memory: &mut MemoryDiagnostics) {
        memory.index_tracking_payload_bytes += std::mem::size_of::<Self>()
            + self.entries.len() * std::mem::size_of::<(ItemId, IndexedEntry)>()
            + self.slots.capacity() * std::mem::size_of::<Option<ItemId>>()
            + self.free_slots.capacity() * std::mem::size_of::<u32>();
        for entry in self.entries.values() {
            memory.index_tracking_payload_bytes += entry.characters.len()
                * std::mem::size_of::<char>()
                + entry.bigrams.len() * std::mem::size_of::<[char; 2]>()
                + entry.trigrams.len() * std::mem::size_of::<[char; 3]>();
            for keys in [
                &entry.original_stems,
                &entry.normalized_stems,
                &entry.reading_kana,
                &entry.reading_romaji,
                &entry.boundary_signatures,
                &entry.consonant_signatures,
            ] {
                memory.index_tracking_payload_bytes += keys.len() * std::mem::size_of::<String>();
                memory.index_key_capacity_bytes += keys.iter().map(String::capacity).sum::<usize>();
            }
            memory.index_tracking_payload_bytes +=
                entry.aliases.len() * std::mem::size_of::<(String, u32)>();
            memory.index_key_capacity_bytes += entry
                .aliases
                .iter()
                .map(|(alias, _)| alias.capacity())
                .sum::<usize>();
        }
        add_posting_memory(&self.characters, memory, |_| 0);
        add_posting_memory(&self.original_stems, memory, String::capacity);
        add_posting_memory(&self.normalized_stems, memory, String::capacity);
        add_posting_memory(&self.reading_kana, memory, String::capacity);
        add_posting_memory(&self.reading_romaji, memory, String::capacity);
        add_weighted_posting_memory(&self.aliases, memory);
        add_posting_memory(&self.boundary_signatures, memory, String::capacity);
        add_posting_memory(&self.consonant_signatures, memory, String::capacity);
        add_posting_memory(&self.bigrams, memory, |_| 0);
        add_posting_memory(&self.trigrams, memory, |_| 0);
    }

    /// Keep postings synchronized with visible, committed store mutations.
    /// Replacement staging does not appear in `StoreChange` until commit.
    pub(crate) fn apply_change(&mut self, change: &StoreChange) {
        if change.changed.is_empty() && change.removed.is_empty() {
            return;
        }
        for id in &change.removed {
            self.remove(id);
        }
        for item in &change.changed {
            self.remove(&item.id);
            self.insert(item);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// Return a bounded deterministic priority set. The caller must still
    /// schedule every candidate outside this set for complete coverage.
    pub(crate) fn priority_ids(&self, program: &QueryProgram) -> Vec<ItemId> {
        self.priority_selection(program).ids
    }

    pub(crate) fn priority_selection(&self, program: &QueryProgram) -> PrioritySelection {
        let mut selected = Vec::new();
        let mut seen = BTreeSet::new();
        let kana_queries = if self.reading_kana.is_empty() {
            Vec::new()
        } else {
            program
                .terms()
                .iter()
                .map(|term| {
                    let mut paths = term.graph.priority_kana_paths(8);
                    if !term.normalized.is_empty()
                        && term
                            .normalized
                            .chars()
                            .all(|ch| matches!(ch as u32, 0x3041..=0x3096))
                        && !paths.iter().any(|path| path == term.normalized.as_ref())
                    {
                        paths.push(term.normalized.to_string());
                    }
                    paths
                })
                .collect::<Vec<_>>()
        };

        for term in program.terms() {
            if let Some(ids) = self.original_stems.get(&term.original) {
                append(
                    ids,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    EXACT_STAGE_LIMIT,
                );
            }
        }
        for term in program.terms() {
            if let Some(ids) = self.normalized_stems.get(term.normalized.as_ref()) {
                append(
                    ids,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    EXACT_STAGE_LIMIT,
                );
            }
        }
        for term in program.terms() {
            if !term.normalized.is_empty()
                && term
                    .normalized
                    .bytes()
                    .any(|byte| byte.is_ascii_alphabetic())
                && let Some(ids) = self.reading_romaji.get(term.normalized.as_ref())
            {
                append(
                    ids,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    READING_EXACT_STAGE_LIMIT,
                );
            }
        }
        for paths in &kana_queries {
            for path in paths {
                if let Some(ids) = self.reading_kana.get(path) {
                    append(
                        ids,
                        &self.slots,
                        &mut selected,
                        &mut seen,
                        READING_EXACT_STAGE_LIMIT,
                    );
                }
            }
        }
        for term in program.terms() {
            if let Some(ids) = self.aliases.get(term.normalized.as_ref()) {
                append_weighted(
                    ids,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    ALIAS_EXACT_STAGE_LIMIT,
                );
            }
        }

        // Prefixes are useful while the user is still typing. A BTreeMap
        // range visits only stems near the query prefix. One-character input
        // keeps exact postings but skips broad prefix hints: it is too
        // ambiguous to justify a second candidate pass before the full scan.
        for term in program.terms() {
            if term.normalized.chars().count() >= 2 {
                append_prefix(
                    &self.normalized_stems,
                    term.normalized.as_ref(),
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    PREFIX_STAGE_LIMIT,
                );
            }
        }
        for term in program.terms() {
            if term.normalized.chars().count() >= 2
                && term
                    .normalized
                    .bytes()
                    .any(|byte| byte.is_ascii_alphabetic())
            {
                append_prefix(
                    &self.reading_romaji,
                    term.normalized.as_ref(),
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    READING_PREFIX_STAGE_LIMIT,
                );
            }
        }
        for paths in &kana_queries {
            for path in paths {
                if path.chars().count() >= 2 {
                    append_prefix(
                        &self.reading_kana,
                        path,
                        &self.slots,
                        &mut selected,
                        &mut seen,
                        READING_PREFIX_STAGE_LIMIT,
                    );
                }
            }
        }
        for term in program.terms() {
            if term.normalized.chars().count() >= 2 {
                append_weighted_prefix(
                    &self.aliases,
                    term.normalized.as_ref(),
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    ALIAS_PREFIX_STAGE_LIMIT,
                );
            }
        }

        // Boundary signatures favor acronym-like input at source word and
        // camel-case boundaries. Signatures are stored only for original
        // fields, so adding readings cannot manufacture an English acronym.
        for term in program.terms() {
            if term.normalized.chars().count() < 2 {
                continue;
            }
            append_prefix(
                &self.boundary_signatures,
                term.normalized.as_ref(),
                &self.slots,
                &mut selected,
                &mut seen,
                BOUNDARY_STAGE_LIMIT,
            );
        }

        // Consonant keys are derived only from ReadingRomaji representations.
        // They must never index arbitrary English path text. Querying these
        // postings is additionally restricted to the same leading omitted-
        // vowel clusters supported by the input abbreviation route; a plain
        // English word with the same consonant skeleton stays on later hints.
        for term in program.terms() {
            if term.normalized.len() < 6
                || !has_leading_consonant_abbreviation(term.normalized.as_ref())
            {
                continue;
            }
            if let Some(key) = consonant_key(term.normalized.as_ref()) {
                append_prefix(
                    &self.consonant_signatures,
                    &key,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    CONSONANT_STAGE_LIMIT,
                );
            }
        }

        let publish_len = selected.len();

        // Every nonempty graph path needs its first character somewhere in
        // the matching value. Prefer less common root characters, which also
        // lets dictionary-expanded Japanese paths reach the first batch.
        // This is a priority hint only: the full complement handles edits,
        // derived representations, and paths not represented by this hint.
        if program
            .terms()
            .iter()
            .any(|term| term.normalized.chars().count() >= 2)
        {
            let mut root_characters = BTreeSet::new();
            for term in program.terms() {
                root_characters.extend(term.graph.outgoing(0).iter().map(|edge| edge.ch));
            }
            let mut postings: Vec<_> = root_characters
                .into_iter()
                .filter_map(|ch| self.characters.get(&ch).map(|ids| (ids.len(), ch, ids)))
                .collect();
            postings.sort_unstable_by_key(|(count, ch, _)| (*count, *ch));
            for (_, _, ids) in postings {
                append(
                    ids,
                    &self.slots,
                    &mut selected,
                    &mut seen,
                    CHARACTER_STAGE_LIMIT,
                );
                if selected.len() == CHARACTER_STAGE_LIMIT {
                    break;
                }
            }
        }

        // Local n-grams prioritize dense literal matches. A long-gap match
        // can contain none of these grams, so this stage cannot exclude any
        // candidate from the complete scan.
        for term in program.terms() {
            let chars: Vec<char> = term.normalized.chars().collect();
            if chars.len() < 2 {
                continue;
            }
            if chars.len() >= 3 {
                let mut trigrams: Vec<_> = chars
                    .windows(3)
                    .filter_map(|window| {
                        let key = [window[0], window[1], window[2]];
                        self.trigrams.get(&key).map(|ids| (ids.len(), key, ids))
                    })
                    .collect();
                trigrams.sort_unstable_by_key(|(count, key, _)| (*count, *key));
                for (_, _, ids) in trigrams {
                    append(
                        ids,
                        &self.slots,
                        &mut selected,
                        &mut seen,
                        PRIORITY_LIMIT - 16,
                    );
                }
            }
            let mut bigrams: Vec<_> = chars
                .windows(2)
                .filter_map(|window| {
                    let key = [window[0], window[1]];
                    self.bigrams.get(&key).map(|ids| (ids.len(), key, ids))
                })
                .collect();
            bigrams.sort_unstable_by_key(|(count, key, _)| (*count, *key));
            for (_, _, ids) in bigrams {
                append(ids, &self.slots, &mut selected, &mut seen, PRIORITY_LIMIT);
            }
        }
        PrioritySelection {
            ids: selected,
            publish_len,
        }
    }

    fn insert(&mut self, item: &Arc<PreparedItem>) {
        let Some(slot) = self.free_slots.pop().or_else(|| {
            let slot = u32::try_from(self.slots.len()).ok()?;
            self.slots.push(None);
            Some(slot)
        }) else {
            // The full matcher remains complete even if an impossibly large
            // corpus exceeds the priority index's 32-bit slot space.
            return;
        };
        self.slots[slot as usize] = Some(item.id.clone());
        let mut entry = IndexedEntry {
            slot,
            characters: BTreeSet::new(),
            original_stems: BTreeSet::new(),
            normalized_stems: BTreeSet::new(),
            reading_kana: BTreeSet::new(),
            reading_romaji: BTreeSet::new(),
            aliases: BTreeSet::new(),
            boundary_signatures: BTreeSet::new(),
            consonant_signatures: BTreeSet::new(),
            bigrams: BTreeSet::new(),
            trigrams: BTreeSet::new(),
        };
        // Give word/path boundary initials room before filling the remaining
        // posting budget with ordinary characters. Missing postings are only
        // missed priority hints; the complete scan still sees every item.
        for field in &item.fields {
            for value in &field.values {
                extend_characters(
                    &mut entry.characters,
                    value
                        .chars()
                        .iter()
                        .filter(|prepared| prepared.boundary != Boundary::None)
                        .map(|prepared| prepared.ch),
                );
            }
        }
        for field in &item.fields {
            for value in &field.values {
                extend_characters(
                    &mut entry.characters,
                    value.chars().iter().map(|prepared| prepared.ch),
                );
                if entry.boundary_signatures.len() < MAX_BOUNDARY_SIGNATURES_PER_ITEM {
                    let signature: String = value
                        .chars()
                        .iter()
                        .filter(|prepared| prepared.boundary != Boundary::None)
                        .take(MAX_SIGNATURE_CHARS)
                        .map(|prepared| prepared.ch)
                        .collect();
                    if signature.chars().count() >= 2 {
                        entry.boundary_signatures.insert(signature);
                    }
                }
                if field.id.as_str() == "stem" {
                    entry.original_stems.insert(value.original().to_owned());
                    entry
                        .normalized_stems
                        .insert(value.chars().iter().map(|prepared| prepared.ch).collect());
                    for window in value.chars().windows(2) {
                        if entry.bigrams.len() == MAX_BIGRAMS_PER_ITEM {
                            break;
                        }
                        entry.bigrams.insert([window[0].ch, window[1].ch]);
                    }
                    for window in value.chars().windows(3) {
                        if entry.trigrams.len() == MAX_TRIGRAMS_PER_ITEM {
                            break;
                        }
                        entry
                            .trigrams
                            .insert([window[0].ch, window[1].ch, window[2].ch]);
                    }
                }
            }
        }
        for representation in &item.representations {
            if matches!(
                representation.kind,
                RepresentationKind::GeneratedReadingKana
                    | RepresentationKind::GeneratedReadingRomaji
            ) {
                // Generated readings are hypotheses. They remain available to
                // the complete scan but must not gain early publication from
                // any representation-derived posting.
                continue;
            }
            extend_characters(
                &mut entry.characters,
                representation
                    .text
                    .chars()
                    .iter()
                    .map(|prepared| prepared.ch),
            );
            if matches!(
                representation.kind,
                RepresentationKind::ReadingKana
                    | RepresentationKind::ReadingRomaji
                    | RepresentationKind::ReadingMixed
                    | RepresentationKind::ReadingMixedRomaji
            ) {
                let text: String = representation
                    .text
                    .chars()
                    .iter()
                    .map(|prepared| prepared.ch)
                    .collect();
                if matches!(
                    representation.kind,
                    RepresentationKind::ReadingKana | RepresentationKind::ReadingMixed
                ) {
                    entry.reading_kana.insert(text);
                } else {
                    if entry.consonant_signatures.len() < MAX_CONSONANT_SIGNATURES_PER_ITEM
                        && let Some(key) = consonant_key(&text)
                    {
                        entry.consonant_signatures.insert(key);
                    }
                    entry.reading_romaji.insert(text);
                }
            } else if representation.kind == RepresentationKind::Alias {
                let text: String = representation
                    .text
                    .chars()
                    .iter()
                    .map(|prepared| prepared.ch)
                    .collect();
                let cost = representation
                    .cost
                    .saturating_add(representation.confidence.ranking_penalty());
                entry.aliases.insert((text, cost));
            }
        }
        for &ch in &entry.characters {
            self.characters.entry(ch).or_default().insert(slot);
        }
        for stem in &entry.original_stems {
            self.original_stems
                .entry(stem.clone())
                .or_default()
                .insert(slot);
        }
        for stem in &entry.normalized_stems {
            self.normalized_stems
                .entry(stem.clone())
                .or_default()
                .insert(slot);
        }
        for reading in &entry.reading_kana {
            self.reading_kana
                .entry(reading.clone())
                .or_default()
                .insert(slot);
        }
        for reading in &entry.reading_romaji {
            self.reading_romaji
                .entry(reading.clone())
                .or_default()
                .insert(slot);
        }
        for (alias, cost) in &entry.aliases {
            self.aliases
                .entry(alias.clone())
                .or_default()
                .insert(WeightedSlot { cost: *cost, slot });
        }
        for signature in &entry.boundary_signatures {
            self.boundary_signatures
                .entry(signature.clone())
                .or_default()
                .insert(slot);
        }
        for signature in &entry.consonant_signatures {
            self.consonant_signatures
                .entry(signature.clone())
                .or_default()
                .insert(slot);
        }
        for &gram in &entry.bigrams {
            self.bigrams.entry(gram).or_default().insert(slot);
        }
        for &gram in &entry.trigrams {
            self.trigrams.entry(gram).or_default().insert(slot);
        }
        self.entries.insert(item.id.clone(), entry);
    }

    fn remove(&mut self, id: &ItemId) {
        let Some(entry) = self.entries.remove(id) else {
            return;
        };
        self.slots[entry.slot as usize] = None;
        self.free_slots.push(entry.slot);
        for ch in entry.characters {
            remove_posting(&mut self.characters, &ch, entry.slot);
        }
        for stem in entry.original_stems {
            remove_posting(&mut self.original_stems, &stem, entry.slot);
        }
        for stem in entry.normalized_stems {
            remove_posting(&mut self.normalized_stems, &stem, entry.slot);
        }
        for reading in entry.reading_kana {
            remove_posting(&mut self.reading_kana, &reading, entry.slot);
        }
        for reading in entry.reading_romaji {
            remove_posting(&mut self.reading_romaji, &reading, entry.slot);
        }
        for (alias, cost) in entry.aliases {
            remove_weighted_posting(
                &mut self.aliases,
                &alias,
                WeightedSlot {
                    cost,
                    slot: entry.slot,
                },
            );
        }
        for signature in entry.boundary_signatures {
            remove_posting(&mut self.boundary_signatures, &signature, entry.slot);
        }
        for signature in entry.consonant_signatures {
            remove_posting(&mut self.consonant_signatures, &signature, entry.slot);
        }
        for gram in entry.bigrams {
            remove_posting(&mut self.bigrams, &gram, entry.slot);
        }
        for gram in entry.trigrams {
            remove_posting(&mut self.trigrams, &gram, entry.slot);
        }
    }
}

fn add_posting_memory<K: Ord>(
    postings: &BTreeMap<K, BTreeSet<u32>>,
    memory: &mut MemoryDiagnostics,
    key_capacity: impl Fn(&K) -> usize,
) {
    memory.index_tracking_payload_bytes +=
        postings.len() * std::mem::size_of::<(K, BTreeSet<u32>)>();
    memory.index_key_capacity_bytes += postings.keys().map(key_capacity).sum::<usize>();
    memory.index_posting_payload_bytes += postings
        .values()
        .map(|ids| ids.len() * std::mem::size_of::<u32>())
        .sum::<usize>();
}

fn add_weighted_posting_memory(
    postings: &BTreeMap<String, BTreeSet<WeightedSlot>>,
    memory: &mut MemoryDiagnostics,
) {
    memory.index_tracking_payload_bytes +=
        postings.len() * std::mem::size_of::<(String, BTreeSet<WeightedSlot>)>();
    memory.index_key_capacity_bytes += postings.keys().map(String::capacity).sum::<usize>();
    memory.index_posting_payload_bytes += postings
        .values()
        .map(|ids| ids.len() * std::mem::size_of::<WeightedSlot>())
        .sum::<usize>();
}

fn append(
    ids: &BTreeSet<u32>,
    slots: &[Option<ItemId>],
    selected: &mut Vec<ItemId>,
    seen: &mut BTreeSet<u32>,
    limit: usize,
) {
    for &slot in ids {
        if selected.len() == limit {
            break;
        }
        if seen.insert(slot)
            && let Some(id) = slots[slot as usize].as_ref()
        {
            selected.push(id.clone());
        }
    }
}

fn append_weighted(
    ids: &BTreeSet<WeightedSlot>,
    slots: &[Option<ItemId>],
    selected: &mut Vec<ItemId>,
    seen: &mut BTreeSet<u32>,
    limit: usize,
) {
    for posting in ids {
        if selected.len() == limit {
            break;
        }
        if seen.insert(posting.slot)
            && let Some(id) = slots[posting.slot as usize].as_ref()
        {
            selected.push(id.clone());
        }
    }
}

fn extend_characters(characters: &mut BTreeSet<char>, values: impl IntoIterator<Item = char>) {
    for character in values {
        if characters.len() == MAX_CHARACTER_POSTINGS_PER_ITEM {
            break;
        }
        characters.insert(character);
    }
}

fn append_prefix(
    postings: &BTreeMap<String, BTreeSet<u32>>,
    prefix: &str,
    slots: &[Option<ItemId>],
    selected: &mut Vec<ItemId>,
    seen: &mut BTreeSet<u32>,
    limit: usize,
) {
    if prefix.is_empty() || selected.len() == limit {
        return;
    }
    for (key, ids) in postings.range(prefix.to_owned()..) {
        if !key.starts_with(prefix) || selected.len() == limit {
            break;
        }
        append(ids, slots, selected, seen, limit);
    }
}

fn append_weighted_prefix(
    postings: &BTreeMap<String, BTreeSet<WeightedSlot>>,
    prefix: &str,
    slots: &[Option<ItemId>],
    selected: &mut Vec<ItemId>,
    seen: &mut BTreeSet<u32>,
    limit: usize,
) {
    if prefix.is_empty() || selected.len() == limit {
        return;
    }
    let remaining = limit - selected.len();
    let mut best_by_slot = BTreeMap::<u32, u32>::new();
    for (key, ids) in postings.range(prefix.to_owned()..) {
        if !key.starts_with(prefix) {
            break;
        }
        for posting in ids {
            if seen.contains(&posting.slot) {
                continue;
            }
            best_by_slot
                .entry(posting.slot)
                .and_modify(|cost| *cost = (*cost).min(posting.cost))
                .or_insert(posting.cost);
            if best_by_slot.len() > remaining {
                let worst = best_by_slot
                    .iter()
                    .max_by_key(|(slot, cost)| (**cost, **slot))
                    .map(|(slot, _)| *slot)
                    .expect("overflowing bounded alias set has a worst member");
                best_by_slot.remove(&worst);
            }
        }
    }
    let best = best_by_slot
        .into_iter()
        .map(|(slot, cost)| WeightedSlot { cost, slot })
        .collect::<BTreeSet<_>>();
    append_weighted(&best, slots, selected, seen, limit);
}

fn consonant_key(text: &str) -> Option<String> {
    if text.len() > MAX_CONSONANT_SOURCE_BYTES
        || !text.bytes().all(|byte| byte.is_ascii_lowercase())
    {
        return None;
    }
    let key: String = text
        .bytes()
        .filter(|byte| !matches!(byte, b'a' | b'e' | b'i' | b'o' | b'u'))
        .map(char::from)
        .collect();
    (key.len() >= 3).then_some(key)
}

fn remove_posting<K: Ord>(postings: &mut BTreeMap<K, BTreeSet<u32>>, key: &K, slot: u32) {
    if let Some(ids) = postings.get_mut(key) {
        ids.remove(&slot);
        if ids.is_empty() {
            postings.remove(key);
        }
    }
}

fn remove_weighted_posting(
    postings: &mut BTreeMap<String, BTreeSet<WeightedSlot>>,
    key: &str,
    posting: WeightedSlot,
) {
    if let Some(ids) = postings.get_mut(key) {
        ids.remove(&posting);
        if ids.is_empty() {
            postings.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::japanese::StaticExpander;
    use crate::model::{
        Batch, FieldId, InterpretationKind, Item, Normalization, ProducerEpoch, ReplaceMode,
        SourceId,
    };
    use crate::query::QueryCompiler;
    use crate::representation::{Confidence, OriginSpan, ProviderIdentity, RepresentationInput};
    use crate::store::Store;

    fn fixture(
        items: impl IntoIterator<Item = Item>,
    ) -> (Store, SourceId, ProducerEpoch, CandidateIndex) {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let batch = items.into_iter().fold(Batch::new(), Batch::upsert);
        let change = store
            .apply_batch(&source, epoch, None, batch, Normalization::default())
            .expect("batch");
        let mut index = CandidateIndex::new();
        index.apply_change(&change);
        (store, source, epoch, index)
    }

    fn candidate_recall_at(
        index: &CandidateIndex,
        query: &QueryProgram,
        relevant: &[&str],
        m: usize,
    ) -> (usize, usize) {
        let first_stage: BTreeSet<_> = index
            .priority_ids(query)
            .into_iter()
            .take(m)
            .filter_map(|id| id.key_utf8().map(str::to_owned))
            .collect();
        (
            relevant
                .iter()
                .filter(|key| first_stage.contains(**key))
                .count(),
            relevant.len(),
        )
    }

    #[test]
    fn update_and_delete_remove_stale_postings() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let mut index = CandidateIndex::new();
        let first = store
            .apply_batch(
                &source,
                epoch,
                None,
                crate::model::Batch::new().upsert(Item::new("a").field("stem", "first")),
                Normalization::default(),
            )
            .expect("insert");
        index.apply_change(&first);
        let compiler = QueryCompiler::new(StaticExpander::new());
        let first_query = compiler.compile("first").expect("query");
        assert_eq!(index.priority_ids(&first_query).len(), 1);

        let updated = store
            .apply_batch(
                &source,
                epoch,
                None,
                crate::model::Batch::new().upsert(Item::new("a").field("stem", "second")),
                Normalization::default(),
            )
            .expect("update");
        index.apply_change(&updated);
        assert!(index.priority_ids(&first_query).is_empty());
        assert!(!index.trigrams.contains_key(&['f', 'i', 'r']));
        let second_query = compiler.compile("second").expect("query");
        assert_eq!(index.priority_ids(&second_query).len(), 1);

        let deleted = store
            .apply_batch(
                &source,
                epoch,
                None,
                crate::model::Batch::new().remove("a"),
                Normalization::default(),
            )
            .expect("delete");
        index.apply_change(&deleted);
        assert!(index.priority_ids(&second_query).is_empty());
        assert!(index.slots.iter().all(Option::is_none));
    }

    #[test]
    fn rare_dictionary_path_enters_the_priority_batch() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source).expect("source");
        let source = SourceId::new("files");
        let mut batch = crate::model::Batch::new();
        for number in 0..5 {
            batch = batch.upsert(
                Item::new(format!("ascii-{number}"))
                    .field("title", format!("some unrelated text {number}")),
            );
        }
        batch = batch.upsert(Item::new("japanese").field("title", "消化器内科"));
        let change = store
            .apply_batch(&source, epoch, None, batch, Normalization::default())
            .expect("batch");
        let mut index = CandidateIndex::new();
        index.apply_change(&change);
        let compiler = QueryCompiler::new(StaticExpander::new().with(
            "syokakinaika",
            "消化器内科",
            InterpretationKind::DictionaryExact,
        ));
        let query = compiler.compile("syokakinaika").expect("query");
        let priority = index.priority_ids(&query);
        assert_eq!(
            priority.first().and_then(ItemId::key_utf8),
            Some("japanese")
        );
        assert_eq!(
            candidate_recall_at(&index, &query, &["japanese"], 20),
            (1, 1)
        );
    }

    #[test]
    fn short_prefix_and_boundary_acronym_have_first_stage_recall() {
        let (_, _, _, index) = fixture([
            Item::new("one-exact").field("stem", "a"),
            Item::new("short").field("stem", "alpha"),
            Item::new("decoy").field("title", "another ordinary phrase"),
            Item::new("acronym").field("title", "A Big Component"),
        ]);
        let compiler = QueryCompiler::new(StaticExpander::new());
        let one = compiler.compile("a").expect("one-character query");
        assert_eq!(
            index
                .priority_ids(&one)
                .iter()
                .filter_map(ItemId::key_utf8)
                .collect::<Vec<_>>(),
            vec!["one-exact"]
        );
        let short = compiler.compile("al").expect("short query");
        assert_eq!(candidate_recall_at(&index, &short, &["short"], 20), (1, 1));
        let acronym = compiler.compile("abc").expect("acronym query");
        assert_eq!(
            index.boundary_signatures.get("abc").map(BTreeSet::len),
            Some(1)
        );
        assert_eq!(index.priority_ids(&acronym)[0].key_utf8(), Some("acronym"));
        assert_eq!(
            candidate_recall_at(&index, &acronym, &["acronym"], 20),
            (1, 1)
        );
    }

    #[test]
    fn reading_exact_and_prefix_postings_follow_provider_updates_and_deletion() {
        let stem = "今回";
        let provider = ProviderIdentity::new("fixture", "1", 1).expect("provider");
        let reading = |kind, text: &str| {
            RepresentationInput::new(
                kind,
                text,
                vec![OriginSpan::new(
                    FieldId::new("stem"),
                    0,
                    0..stem.len(),
                    0..text.len(),
                )],
                provider.clone(),
                Confidence::CERTAIN,
                0,
            )
        };
        let (mut store, source, epoch, mut index) = fixture([
            Item::new("reading")
                .field("stem", stem)
                .representation(reading(RepresentationKind::ReadingKana, "こんかい"))
                .representation(reading(RepresentationKind::ReadingRomaji, "konkai")),
            Item::new("english").field("path", "unrelated.txt"),
        ]);
        let compiler = QueryCompiler::new(StaticExpander::new().with(
            "konkai",
            "こんかい",
            InterpretationKind::Kana,
        ));
        let full = compiler.compile("konkai").expect("romaji query");
        let short = compiler.compile("ko").expect("short romaji prefix");
        let one_romaji = compiler.compile("k").expect("one romaji character");
        let kana = compiler.compile("こん").expect("kana prefix");
        let one_kana = compiler.compile("こ").expect("one kana character");
        assert_eq!(
            index.reading_kana.get("こんかい").map(BTreeSet::len),
            Some(1)
        );
        assert_eq!(
            index.reading_romaji.get("konkai").map(BTreeSet::len),
            Some(1)
        );
        for query in [&full, &short, &kana] {
            assert_eq!(index.priority_ids(query)[0].key_utf8(), Some("reading"));
            assert_eq!(candidate_recall_at(&index, query, &["reading"], 20), (1, 1));
        }
        for query in [&one_romaji, &one_kana] {
            assert!(
                index
                    .priority_ids(query)
                    .iter()
                    .all(|id| id.key_utf8() != Some("reading"))
            );
        }

        let changed = store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("reading")
                        .field("stem", stem)
                        .representation(reading(RepresentationKind::ReadingKana, "きょう"))
                        .representation(reading(RepresentationKind::ReadingRomaji, "kyou")),
                ),
                Normalization::default(),
            )
            .expect("provider reading update");
        index.apply_change(&changed);
        assert!(!index.reading_kana.contains_key("こんかい"));
        assert!(!index.reading_romaji.contains_key("konkai"));
        assert!(
            index
                .reading_romaji
                .keys()
                .all(|key| !key.starts_with("ko"))
        );
        let new_query = compiler.compile("ky").expect("new prefix");
        assert_eq!(
            index.priority_ids(&new_query)[0].key_utf8(),
            Some("reading")
        );

        let removed = store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().remove("reading"),
                Normalization::default(),
            )
            .expect("delete reading");
        index.apply_change(&removed);
        assert!(index.priority_ids(&new_query).is_empty());
        assert!(!index.reading_kana.contains_key("きょう"));
        assert!(!index.reading_romaji.contains_key("kyou"));
    }

    #[test]
    fn trigram_rescues_dense_substring_but_long_gap_can_miss_first_stage() {
        let mut items = Vec::new();
        for number in 0..700 {
            items.push(Item::new(format!("decoy-{number:03}")).field("title", "axxxq"));
        }
        items.push(Item::new("dense").field("stem", "xabcx"));
        items.push(Item::new("long-gap").field("title", "axxxbxxxc"));
        let (_, _, _, index) = fixture(items);
        let query = QueryCompiler::new(StaticExpander::new())
            .compile("abc")
            .expect("query");
        assert_eq!(
            index.trigrams.get(&['a', 'b', 'c']).map(BTreeSet::len),
            Some(1)
        );
        assert_eq!(
            candidate_recall_at(&index, &query, &["dense", "long-gap"], 512),
            (1, 2)
        );
        assert!(
            index
                .priority_ids(&query)
                .iter()
                .any(|id| id.key_utf8() == Some("dense"))
        );
        assert!(
            !index
                .priority_ids(&query)
                .iter()
                .any(|id| id.key_utf8() == Some("long-gap"))
        );
    }

    #[test]
    fn two_character_bigram_rescues_a_substring_after_root_posting_budget() {
        let mut items = Vec::new();
        for number in 0..700 {
            items.push(Item::new(format!("decoy-{number:03}")).field("title", "bxxy"));
        }
        items.push(Item::new("dense").field("stem", "xbcx"));
        let (_, _, _, index) = fixture(items);
        let query = QueryCompiler::new(StaticExpander::new())
            .compile("bc")
            .expect("query");
        assert_eq!(index.bigrams.get(&['b', 'c']).map(BTreeSet::len), Some(1));
        assert_eq!(candidate_recall_at(&index, &query, &["dense"], 512), (1, 1));
    }

    #[test]
    fn posting_counts_are_bounded_for_long_candidates() {
        let (_, _, _, index) =
            fixture([Item::new("long").field("stem", "abcdefghijklmnopqrstuvwxyz0123456789")]);
        let entry = index.entries.values().next().expect("entry");
        assert!(entry.characters.len() <= MAX_CHARACTER_POSTINGS_PER_ITEM);
        assert!(entry.bigrams.len() <= MAX_BIGRAMS_PER_ITEM);
        assert!(entry.trigrams.len() <= MAX_TRIGRAMS_PER_ITEM);
        assert!(entry.boundary_signatures.len() <= MAX_BOUNDARY_SIGNATURES_PER_ITEM);
    }

    #[test]
    fn consonant_signature_only_indexes_reading_romaji() {
        let original = "消化器内科";
        let reading = "shoukakinaika";
        let representation = RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            reading,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..original.len(),
                0..reading.len(),
            )],
            ProviderIdentity::new("fixture", "1", 1).expect("provider"),
            Confidence::CERTAIN,
            0,
        );
        let english_decoy = "ぷしょびけ";
        let english_decoy_reading = RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            "pushobike",
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..english_decoy.len(),
                0.."pushobike".len(),
            )],
            ProviderIdentity::new("fixture", "1", 1).expect("provider"),
            Confidence::CERTAIN,
            0,
        );
        let (_, _, _, index) = fixture([
            Item::new("english").field("path", "shoukakinaika"),
            Item::new("english-exact").field("stem", "pushbike"),
            Item::new("reading")
                .field("stem", original)
                .representation(representation),
            Item::new("english-reading-decoy")
                .field("stem", english_decoy)
                .representation(english_decoy_reading),
        ]);
        let query = QueryCompiler::new(StaticExpander::new())
            .compile("shkakinaika")
            .expect("query");
        let skeleton = consonant_key("shoukakinaika").expect("skeleton");
        assert_eq!(
            index.consonant_signatures.get(&skeleton).map(BTreeSet::len),
            Some(1)
        );
        assert_eq!(index.priority_ids(&query)[0].key_utf8(), Some("reading"));
        assert_eq!(
            candidate_recall_at(&index, &query, &["reading"], 20),
            (1, 1)
        );

        let english_query = QueryCompiler::new(StaticExpander::new())
            .compile("pushbike")
            .expect("English query");
        let english_selection = index.priority_selection(&english_query);
        let english_priority = english_selection
            .ids
            .into_iter()
            .take(english_selection.publish_len)
            .filter_map(|id| id.key_utf8().map(str::to_owned))
            .collect::<Vec<_>>();
        assert!(english_priority.contains(&"english-exact".to_owned()));
        assert!(!english_priority.contains(&"english-reading-decoy".to_owned()));
    }

    #[test]
    fn alias_priority_index_is_item_scoped_and_confidence_ordered() {
        let field = FieldId::new("stem");
        let provider =
            ProviderIdentity::new("curated-alias", "fixture-1", 1).expect("provider identity");
        let alias = |source: &str, confidence| {
            RepresentationInput::new(
                RepresentationKind::Alias,
                "コンピュータ",
                vec![OriginSpan::new(
                    field.clone(),
                    0,
                    0..source.len(),
                    0.."コンピュータ".len(),
                )],
                provider.clone(),
                confidence,
                4,
            )
        };
        let (_, _, _, index) = fixture([
            Item::new("a-low")
                .field("stem", "計算装置")
                .representation(alias(
                    "計算装置",
                    Confidence::from_percent(40).expect("confidence"),
                )),
            Item::new("z-high")
                .field("stem", "電子計算機")
                .representation(alias("電子計算機", Confidence::CERTAIN)),
            Item::new("same-name-no-alias").field("stem", "電子計算機"),
        ]);
        let compiler = QueryCompiler::new(StaticExpander::new());
        for query in ["コンピュータ", "コンピュ"] {
            let program = compiler.compile(query).expect("query");
            let selection = index.priority_selection(&program);
            let keys = selection
                .ids
                .iter()
                .take(selection.publish_len)
                .filter_map(ItemId::key_utf8)
                .collect::<Vec<_>>();
            assert_eq!(keys, ["z-high", "a-low"]);
            assert!(!keys.contains(&"same-name-no-alias"));
        }
    }

    #[test]
    fn alias_prefix_budget_counts_candidate_ids_instead_of_alias_paths() {
        let slots = vec![
            Some(ItemId::new(SourceId::new("fixture"), "shared")),
            Some(ItemId::new(SourceId::new("fixture"), "second")),
            Some(ItemId::new(SourceId::new("fixture"), "third")),
        ];
        let mut postings = BTreeMap::new();
        postings.insert(
            "alias-a".to_owned(),
            [
                WeightedSlot { cost: 1, slot: 0 },
                WeightedSlot { cost: 3, slot: 1 },
            ]
            .into_iter()
            .collect(),
        );
        postings.insert(
            "alias-b".to_owned(),
            [
                WeightedSlot { cost: 2, slot: 0 },
                WeightedSlot { cost: 4, slot: 2 },
            ]
            .into_iter()
            .collect(),
        );
        let mut selected = Vec::new();
        let mut seen = BTreeSet::new();
        append_weighted_prefix(&postings, "alias-", &slots, &mut selected, &mut seen, 2);
        assert_eq!(
            selected
                .iter()
                .filter_map(ItemId::key_utf8)
                .collect::<Vec<_>>(),
            ["shared", "second"]
        );
    }

    #[test]
    fn alias_update_and_delete_remove_stale_weighted_postings() {
        let mut store = Store::default();
        let source = SourceId::new("files");
        let epoch = store.create_source(source.clone()).expect("source");
        let mut index = CandidateIndex::new();
        let provider =
            ProviderIdentity::new("curated-alias", "fixture-1", 1).expect("provider identity");
        let alias = |text: &str| {
            RepresentationInput::new(
                RepresentationKind::Alias,
                text,
                vec![OriginSpan::new(
                    FieldId::new("stem"),
                    0,
                    0.."original".len(),
                    0..text.len(),
                )],
                provider.clone(),
                Confidence::CERTAIN,
                2,
            )
        };
        let apply = |store: &mut Store, batch| {
            store
                .apply_batch(&source, epoch, None, batch, Normalization::default())
                .expect("batch")
        };
        let compiler = QueryCompiler::new(StaticExpander::new());
        let old_query = compiler.compile("zzzzzz").expect("old query");
        let new_query = compiler.compile("yyyyyy").expect("new query");

        let inserted = apply(
            &mut store,
            Batch::new().upsert(
                Item::new("a")
                    .field("stem", "original")
                    .representation(alias("zzzzzz")),
            ),
        );
        index.apply_change(&inserted);
        assert_eq!(candidate_recall_at(&index, &old_query, &["a"], 20), (1, 1));

        let updated = apply(
            &mut store,
            Batch::new().upsert(
                Item::new("a")
                    .field("stem", "original")
                    .representation(alias("yyyyyy")),
            ),
        );
        index.apply_change(&updated);
        assert!(index.priority_ids(&old_query).is_empty());
        assert!(!index.aliases.contains_key("zzzzzz"));
        assert_eq!(candidate_recall_at(&index, &new_query, &["a"], 20), (1, 1));

        let deleted = apply(&mut store, Batch::new().remove("a"));
        index.apply_change(&deleted);
        assert!(index.priority_ids(&new_query).is_empty());
        assert!(!index.aliases.contains_key("yyyyyy"));
    }

    #[test]
    fn atomic_replace_updates_every_first_stage_posting_on_commit() {
        let (mut store, source, epoch, mut index) = fixture([Item::new("old")
            .field("stem", "oldname")
            .field("title", "A Big Component")]);
        let compiler = QueryCompiler::new(StaticExpander::new());
        let old = compiler.compile("oldname").expect("query");
        let acronym = compiler.compile("abc").expect("query");
        assert_eq!(candidate_recall_at(&index, &old, &["old"], 20), (1, 1));
        assert_eq!(candidate_recall_at(&index, &acronym, &["old"], 20), (1, 1));
        let initial_generation = index.generation();
        let (replacement_id, next_epoch, begin_change) = store
            .begin_replace(&source, epoch, ReplaceMode::Atomic)
            .expect("begin replacement");
        index.apply_change(&begin_change);
        assert_eq!(index.generation(), initial_generation);
        let staged = store
            .apply_batch(
                &source,
                next_epoch,
                Some(replacement_id),
                Batch::new().upsert(Item::new("fresh").field("stem", "newname")),
                Normalization::default(),
            )
            .expect("staged item");
        index.apply_change(&staged);
        assert_eq!(index.generation(), initial_generation);
        let committed = store
            .commit_replace(&source, next_epoch, replacement_id)
            .expect("commit");
        index.apply_change(&committed);
        assert!(index.generation() > initial_generation);
        assert!(
            index
                .priority_ids(&old)
                .iter()
                .all(|id| id.key_utf8() != Some("old"))
        );
        assert!(
            index
                .priority_ids(&acronym)
                .iter()
                .all(|id| id.key_utf8() != Some("old"))
        );
        assert!(!index.original_stems.contains_key("oldname"));
        assert!(!index.boundary_signatures.contains_key("abc"));
        let fresh = compiler.compile("newname").expect("query");
        assert_eq!(candidate_recall_at(&index, &fresh, &["fresh"], 20), (1, 1));
    }
}
