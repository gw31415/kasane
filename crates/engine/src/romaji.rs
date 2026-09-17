use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use thiserror::Error;
use unicode_normalization::{UnicodeNormalization, is_nfc};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RomajiTableError {
    #[error("a romaji rule key cannot be empty")]
    EmptyKey,
    #[error("romaji rule `{key}` has no readings")]
    NoReadings { key: String },
    #[error("romaji rule `{key}` contains an empty reading")]
    EmptyReading { key: String },
}

/// An immutable, compiled romaji conversion table.
///
/// The table is stored as a flat trie and is cheap to clone. Build a customized
/// standard table with [`RomajiTableBuilder::standard`].
#[derive(Clone)]
pub struct RomajiTable {
    inner: Arc<CompiledTable>,
    incremental: Option<Arc<Mutex<IncrementalCache>>>,
}

const MAX_INCREMENTAL_PREFIXES: usize = 8;
const MAX_INCREMENTAL_PREFIX_OUTPUTS: usize = 64;
const MAX_INCREMENTAL_PREFIX_OUTPUT_BYTES: usize = 64 * 1024;

/// Bounded counters for the confirmed-prefix conversion cache.
///
/// The cache only retains input that cannot change when more keys are appended.
/// Pending suffixes such as `n`, `sh`, and a carried sokuon consonant are always
/// converted again. These counters measure conversion work, not dictionary
/// lookup, query graph construction, candidate scoring, or UI latency.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RomajiIncrementalDiagnostics {
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub reused_input_bytes: u64,
    pub newly_confirmed_input_bytes: u64,
    pub unstable_input_bytes: u64,
    pub cache_overflows: u64,
    pub cached_prefixes: usize,
    pub cached_output_paths: usize,
    pub cached_payload_bytes: usize,
}

#[derive(Debug, Default)]
struct IncrementalCache {
    entries: VecDeque<ConfirmedPrefix>,
    counters: IncrementalCounters,
}

#[derive(Debug, Default)]
struct IncrementalCounters {
    hits: u64,
    misses: u64,
    reused_input_bytes: u64,
    newly_confirmed_input_bytes: u64,
    unstable_input_bytes: u64,
    overflows: u64,
}

#[derive(Debug, Clone)]
struct ConfirmedPrefix {
    input: String,
    outputs: Vec<String>,
}

impl fmt::Debug for RomajiTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RomajiTable")
            .field("rules", &self.inner.rules.len())
            .field("nodes", &self.inner.nodes.len())
            .finish()
    }
}

impl Default for RomajiTable {
    fn default() -> Self {
        Self::standard()
    }
}

impl RomajiTable {
    #[must_use]
    pub fn standard() -> Self {
        static STANDARD: OnceLock<Arc<CompiledTable>> = OnceLock::new();
        let inner = STANDARD.get_or_init(|| {
            RomajiTableBuilder::standard()
                .build()
                .expect("the embedded standard romaji table is valid")
                .inner
        });
        Self {
            inner: Arc::clone(inner),
            incremental: None,
        }
    }

    #[must_use]
    pub fn empty() -> Self {
        RomajiTableBuilder::empty()
            .build()
            .expect("an empty romaji table is valid")
    }

    /// Known flat-table payload; the Arc control block and allocator rounding
    /// are not included. The standard table is shared within this process.
    pub(crate) fn retained_payload_bytes(&self) -> usize {
        let table = &self.inner;
        std::mem::size_of::<CompiledTable>()
            + table.nodes.len() * std::mem::size_of::<TrieNode>()
            + table.edges.len() * std::mem::size_of::<TrieEdge>()
            + table.rules.len() * std::mem::size_of::<CompiledRule>()
            + table.readings.len() * std::mem::size_of::<TextRange>()
            + table.text.len()
            + self
                .incremental_cache()
                .as_deref()
                .map_or(0, incremental_payload_bytes)
    }

    /// Returns counters and retained payload for the bounded confirmed-prefix
    /// cache. It is intended for tests and benchmark attribution.
    #[doc(hidden)]
    #[must_use]
    pub fn incremental_diagnostics(&self) -> RomajiIncrementalDiagnostics {
        let Some(cache) = self.incremental_cache() else {
            return RomajiIncrementalDiagnostics::default();
        };
        RomajiIncrementalDiagnostics {
            cache_hits: cache.counters.hits,
            cache_misses: cache.counters.misses,
            reused_input_bytes: cache.counters.reused_input_bytes,
            newly_confirmed_input_bytes: cache.counters.newly_confirmed_input_bytes,
            unstable_input_bytes: cache.counters.unstable_input_bytes,
            cache_overflows: cache.counters.overflows,
            cached_prefixes: cache.entries.len(),
            cached_output_paths: cache.entries.iter().map(|entry| entry.outputs.len()).sum(),
            cached_payload_bytes: incremental_payload_bytes(&cache),
        }
    }

    /// Clears confirmed prefixes and counters without changing the immutable
    /// conversion rules. Interactive benchmarks use this for a cold-query
    /// comparison; normal callers do not need to call it.
    #[doc(hidden)]
    pub fn clear_incremental_cache(&self) {
        if let Some(mut cache) = self.incremental_cache() {
            *cache = IncrementalCache::default();
        }
    }

    /// Enables or disables confirmed-prefix reuse for controlled comparisons.
    /// Disabling it does not change conversion results or the rule table.
    #[doc(hidden)]
    #[must_use]
    pub fn with_incremental_cache(mut self, enabled: bool) -> Self {
        self.incremental = enabled.then(|| Arc::new(Mutex::new(IncrementalCache::default())));
        self
    }

    pub(crate) fn visit_exact<E>(
        &self,
        input: &str,
        scratch: &mut RomajiScratch,
        visit: &mut impl FnMut(&str) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if self.incremental.is_none() {
            scratch.output.clear();
            return visit_exact_from(&self.inner, input, 0, &mut scratch.output, visit);
        }
        let (position, prefixes) = self.prepare_incremental(input);
        for prefix in prefixes {
            scratch.output.clear();
            scratch.output.push_str(&prefix);
            if !visit_exact_from(&self.inner, input, position, &mut scratch.output, visit)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The same longest-rule interpretation as `visit_exact`, kept as
    /// borrowed per-rule alternatives rather than complete output strings.
    /// A caller can join the groups in a DAG without their Cartesian product.
    pub(crate) fn exact_kana_segments(&self, input: &str) -> Option<Vec<Vec<&str>>> {
        let table = &self.inner;
        let mut position = 0usize;
        let mut segments = Vec::new();
        while position < input.len() {
            let (rule_index, matched_bytes) = table.longest_rule(&input[position..])?;
            let rule = &table.rules[rule_index];
            let readings = table
                .readings(rule)
                .filter(|reading| reading.chars().all(|ch| is_hiragana(ch) || ch == 'ー'))
                .collect::<Vec<_>>();
            if readings.is_empty() {
                return None;
            }
            segments.push(readings);
            position += matched_bytes - rule.retain_bytes;
        }
        (!segments.is_empty()).then_some(segments)
    }

    pub(crate) fn visit_predictive<E>(
        &self,
        input: &str,
        scratch: &mut RomajiScratch,
        visit: &mut impl FnMut(&str, PredictionKind) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if self.incremental.is_none() {
            scratch.output.clear();
            scratch.seen_predictions.clear();
            return visit_predictive_from(
                &self.inner,
                input,
                0,
                &mut scratch.output,
                &mut scratch.seen_predictions,
                visit,
            );
        }
        let (position, prefixes) = self.prepare_incremental(input);
        for prefix in prefixes {
            scratch.output.clear();
            scratch.output.push_str(&prefix);
            scratch.seen_predictions.clear();
            if !visit_predictive_from(
                &self.inner,
                input,
                position,
                &mut scratch.output,
                &mut scratch.seen_predictions,
                visit,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn prepare_incremental(&self, input: &str) -> (usize, Vec<String>) {
        let mut cache = self
            .incremental_cache()
            .expect("incremental preparation requires an enabled cache");
        let confirmed_end = self.inner.confirmed_prefix_end(input);
        let best = cache
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.input.len() <= confirmed_end && input.starts_with(&entry.input)
            })
            .max_by_key(|(_, entry)| entry.input.len())
            .map(|(index, _)| index);
        let (reused_end, reused_outputs) = if let Some(index) = best {
            let entry = cache
                .entries
                .remove(index)
                .expect("the selected prefix exists");
            let reused_end = entry.input.len();
            let outputs = entry.outputs.clone();
            cache.entries.push_back(entry);
            cache.counters.hits = cache.counters.hits.saturating_add(1);
            cache.counters.reused_input_bytes = cache
                .counters
                .reused_input_bytes
                .saturating_add(reused_end as u64);
            (reused_end, outputs)
        } else {
            cache.counters.misses = cache.counters.misses.saturating_add(1);
            (0, vec![String::new()])
        };
        let mut position = reused_end;
        let mut outputs = reused_outputs;
        if confirmed_end > reused_end {
            match extend_confirmed_outputs(&self.inner, input, reused_end, confirmed_end, &outputs)
            {
                Some(confirmed) => {
                    position = confirmed_end;
                    outputs = confirmed;
                    cache.counters.newly_confirmed_input_bytes = cache
                        .counters
                        .newly_confirmed_input_bytes
                        .saturating_add((confirmed_end - reused_end) as u64);
                    insert_confirmed_prefix(
                        &mut cache.entries,
                        ConfirmedPrefix {
                            input: input[..confirmed_end].to_owned(),
                            outputs: outputs.clone(),
                        },
                    );
                }
                None => {
                    cache.counters.overflows = cache.counters.overflows.saturating_add(1);
                }
            }
        }
        cache.counters.unstable_input_bytes = cache
            .counters
            .unstable_input_bytes
            .saturating_add((input.len() - position) as u64);
        (position, outputs)
    }

    fn incremental_cache(&self) -> Option<MutexGuard<'_, IncrementalCache>> {
        self.incremental.as_ref().map(|cache| {
            cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }
}

/// The apostrophe is an IME key only after `n`, before a vowel or a
/// representation boundary. Other punctuation retains the query's protected
/// literal behavior.
pub(crate) fn ime_n_apostrophe_at(input: &[u8], position: usize) -> bool {
    input.get(position) == Some(&b'\'')
        && position > 0
        && input[position - 1].eq_ignore_ascii_case(&b'n')
        && input.get(position + 1).is_none_or(|next| {
            !next.is_ascii()
                || matches!(next.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u')
        })
}

pub(crate) fn ime_romaji_byte_at(input: &[u8], position: usize) -> bool {
    input[position].is_ascii_alphabetic()
        || input[position] == b'-'
        || ime_n_apostrophe_at(input, position)
}

/// One standard IME spelling of a candidate reading. The spans map each
/// romanized chunk to the kana bytes that produced it; callers can compose
/// them with the reading provider's kana-to-original provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomanizedReading {
    text: String,
    spans: Vec<RomajiConversionSpan>,
}

impl RomanizedReading {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn spans(&self) -> &[RomajiConversionSpan] {
        &self.spans
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomajiConversionSpan {
    reading_byte_range: Range<usize>,
    roman_byte_range: Range<usize>,
}

impl RomajiConversionSpan {
    #[must_use]
    pub const fn reading_byte_range(&self) -> &Range<usize> {
        &self.reading_byte_range
    }

    #[must_use]
    pub const fn roman_byte_range(&self) -> &Range<usize> {
        &self.roman_byte_range
    }
}

/// Produce at most two complete spellings from the embedded standard IME
/// rules: an IME-style path (`si`, `ti`) and a conventional path (`shi`,
/// `chi`). Unknown kana, digits, punctuation, and long marks without an
/// alphabetic key are left to the original or kana search routes. This does
/// not enumerate the Cartesian product of every rule alternative.
#[must_use]
pub fn romanize_standard_reading(reading: &str) -> Vec<RomanizedReading> {
    let mut has_kana = false;
    for ch in reading.chars() {
        if is_hiragana(ch) {
            has_kana = true;
        } else if !ch.is_ascii_alphabetic() {
            return Vec::new();
        }
    }
    if !has_kana {
        return Vec::new();
    }
    let index = STANDARD_REVERSE.get_or_init(ReverseIndex::build);
    let mut result = Vec::with_capacity(2);
    for style in [RomanizationStyle::Ime, RomanizationStyle::Conventional] {
        if let Some(variant) = romanize_with_style(reading, index, style)
            && !result
                .iter()
                .any(|known: &RomanizedReading| known.text == variant.text)
        {
            result.push(variant);
        }
    }
    result
}

/// Builds a romaji table without imposing a configuration-file format.
#[derive(Debug)]
pub struct RomajiTableBuilder {
    rules: BTreeMap<String, RuleDefinition>,
    error: Option<RomajiTableError>,
}

impl RomajiTableBuilder {
    #[must_use]
    pub fn standard() -> Self {
        let mut rules = BTreeMap::<String, RuleDefinition>::new();
        for &(key, reading, retain_bytes) in STANDARD_RULES {
            let definition = rules
                .entry(key.to_owned())
                .or_insert_with(|| RuleDefinition {
                    readings: Vec::new(),
                    retain_bytes,
                });
            if !definition.readings.iter().any(|known| known == reading) {
                definition.readings.push(reading.to_owned());
            }
        }
        // Mozc's preedit table treats `tch` as a carried small-tsu key.
        // The rustmigemo-derived base table does not contain this Hepburn
        // spelling, so retain `ch` for the following `chi` rule.
        rules.insert(
            "tch".to_owned(),
            RuleDefinition {
                readings: vec!["っ".to_owned()],
                retain_bytes: 2,
            },
        );
        Self { rules, error: None }
    }

    #[must_use]
    pub const fn empty() -> Self {
        Self {
            rules: BTreeMap::new(),
            error: None,
        }
    }

    /// Adds readings to a key while retaining its existing readings.
    #[must_use]
    pub fn add<I, S>(mut self, key: impl Into<String>, readings: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if self.error.is_some() {
            return self;
        }
        match prepare_rule(key.into(), readings) {
            Ok((key, readings)) => {
                let definition = self.rules.entry(key).or_insert_with(|| RuleDefinition {
                    readings: Vec::new(),
                    retain_bytes: 0,
                });
                for reading in readings {
                    if !definition.readings.contains(&reading) {
                        definition.readings.push(reading);
                    }
                }
            }
            Err(error) => self.error = Some(error),
        }
        self
    }

    /// Replaces every reading for a key. Standard reprocessing behavior, such
    /// as the retained consonant in `kk`, is preserved for existing keys.
    #[must_use]
    pub fn replace<I, S>(mut self, key: impl Into<String>, readings: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        if self.error.is_some() {
            return self;
        }
        match prepare_rule(key.into(), readings) {
            Ok((key, readings)) => {
                let retain_bytes = self
                    .rules
                    .get(&key)
                    .map_or(0, |definition| definition.retain_bytes);
                self.rules.insert(
                    key,
                    RuleDefinition {
                        readings,
                        retain_bytes,
                    },
                );
            }
            Err(error) => self.error = Some(error),
        }
        self
    }

    /// Removes a key and all of its readings. Removing an unknown key is a no-op.
    #[must_use]
    pub fn remove(mut self, key: impl Into<String>) -> Self {
        if self.error.is_some() {
            return self;
        }
        let key = normalize_key(key.into());
        if key.is_empty() {
            self.error = Some(RomajiTableError::EmptyKey);
        } else {
            self.rules.remove(&key);
        }
        self
    }

    pub fn build(self) -> Result<RomajiTable, RomajiTableError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(RomajiTable {
            inner: Arc::new(CompiledTable::compile(self.rules)),
            incremental: None,
        })
    }
}

fn prepare_rule<I, S>(key: String, readings: I) -> Result<(String, Vec<String>), RomajiTableError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let key = normalize_key(key);
    if key.is_empty() {
        return Err(RomajiTableError::EmptyKey);
    }
    let mut normalized = Vec::<String>::new();
    for reading in readings {
        let reading = reading.into();
        let reading = if is_nfc(&reading) {
            reading
        } else {
            reading.nfc().collect()
        };
        if reading.is_empty() {
            return Err(RomajiTableError::EmptyReading { key });
        }
        if !normalized.contains(&reading) {
            normalized.push(reading);
        }
    }
    if normalized.is_empty() {
        return Err(RomajiTableError::NoReadings { key });
    }
    Ok((key, normalized))
}

fn normalize_key(key: String) -> String {
    if is_nfc(&key) && key.chars().all(is_lowercase_identity) {
        key
    } else {
        key.chars().flat_map(char::to_lowercase).nfc().collect()
    }
}

fn is_lowercase_identity(ch: char) -> bool {
    let mut lowercase = ch.to_lowercase();
    lowercase.next() == Some(ch) && lowercase.next().is_none()
}

#[derive(Debug)]
struct RuleDefinition {
    readings: Vec<String>,
    retain_bytes: usize,
}

#[derive(Debug)]
struct CompiledTable {
    nodes: Box<[TrieNode]>,
    edges: Box<[TrieEdge]>,
    rules: Box<[CompiledRule]>,
    readings: Box<[TextRange]>,
    text: Box<str>,
}

#[derive(Debug)]
struct TrieNode {
    first_edge: usize,
    edge_count: usize,
    terminal_rule: Option<usize>,
    first_descendant_rule: usize,
    descendant_rule_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct TrieEdge {
    ch: char,
    to: usize,
}

#[derive(Debug)]
struct CompiledRule {
    key: TextRange,
    first_reading: usize,
    reading_count: usize,
    retain_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct TextRange {
    start: usize,
    len: usize,
}

#[derive(Debug, Default)]
struct BuildingNode {
    edges: BTreeMap<char, usize>,
    terminal_rule: Option<usize>,
    first_descendant_rule: usize,
    descendant_rule_count: usize,
}

impl CompiledTable {
    fn compile(definitions: BTreeMap<String, RuleDefinition>) -> Self {
        let mut building = vec![BuildingNode {
            first_descendant_rule: usize::MAX,
            ..BuildingNode::default()
        }];
        let mut rules = Vec::with_capacity(definitions.len());
        let mut readings = Vec::<TextRange>::new();
        let mut interned_readings = BTreeMap::<String, TextRange>::new();
        let mut text = String::new();

        for (key, definition) in definitions {
            debug_assert!(definition.retain_bytes < key.len());
            debug_assert!(key.is_char_boundary(key.len() - definition.retain_bytes));
            let rule_index = rules.len();
            let mut node = 0usize;
            register_descendant(&mut building[node], rule_index);
            for ch in key.chars() {
                let next = if let Some(&next) = building[node].edges.get(&ch) {
                    next
                } else {
                    let next = building.len();
                    building.push(BuildingNode {
                        first_descendant_rule: usize::MAX,
                        ..BuildingNode::default()
                    });
                    building[node].edges.insert(ch, next);
                    next
                };
                node = next;
                register_descendant(&mut building[node], rule_index);
            }
            building[node].terminal_rule = Some(rule_index);
            let key_range = append_text(&mut text, &key);
            let first_reading = readings.len();
            for reading in definition.readings {
                let range = if let Some(&range) = interned_readings.get(&reading) {
                    range
                } else {
                    let range = append_text(&mut text, &reading);
                    interned_readings.insert(reading, range);
                    range
                };
                readings.push(range);
            }
            rules.push(CompiledRule {
                key: key_range,
                first_reading,
                reading_count: readings.len() - first_reading,
                retain_bytes: definition.retain_bytes,
            });
        }

        let edge_count = building.iter().map(|node| node.edges.len()).sum();
        let mut nodes = Vec::with_capacity(building.len());
        let mut edges = Vec::with_capacity(edge_count);
        for node in building {
            let first_edge = edges.len();
            edges.extend(node.edges.into_iter().map(|(ch, to)| TrieEdge { ch, to }));
            nodes.push(TrieNode {
                first_edge,
                edge_count: edges.len() - first_edge,
                terminal_rule: node.terminal_rule,
                first_descendant_rule: node.first_descendant_rule,
                descendant_rule_count: node.descendant_rule_count,
            });
        }
        Self {
            nodes: nodes.into_boxed_slice(),
            edges: edges.into_boxed_slice(),
            rules: rules.into_boxed_slice(),
            readings: readings.into_boxed_slice(),
            text: text.into_boxed_str(),
        }
    }

    fn edge(&self, node: usize, ch: char) -> Option<usize> {
        let node = &self.nodes[node];
        self.edges[node.first_edge..node.first_edge + node.edge_count]
            .binary_search_by_key(&ch, |edge| edge.ch)
            .ok()
            .map(|index| self.edges[node.first_edge + index].to)
    }

    fn prefix_node(&self, input: &str) -> Option<usize> {
        input
            .chars()
            .try_fold(0usize, |node, ch| self.edge(node, ch))
    }

    fn longest_rule(&self, input: &str) -> Option<(usize, usize)> {
        let mut node = 0usize;
        let mut longest = None;
        for (offset, ch) in input.char_indices() {
            let Some(next) = self.edge(node, ch) else {
                break;
            };
            node = next;
            if let Some(rule) = self.nodes[node].terminal_rule {
                longest = Some((rule, offset + ch.len_utf8()));
            }
        }
        longest
    }

    /// Returns the byte boundary before the suffix whose interpretation may
    /// change when more input arrives. A terminal rule is stable only when no
    /// longer rule shares the complete remaining key and it retains no input.
    fn confirmed_prefix_end(&self, input: &str) -> usize {
        let mut position = 0usize;
        while position < input.len() {
            let remaining = &input[position..];
            if let Some(node_index) = self.prefix_node(remaining) {
                let node = &self.nodes[node_index];
                let terminal_count = usize::from(node.terminal_rule.is_some());
                let has_longer_rule = node.descendant_rule_count > terminal_count;
                let stable_terminal = node
                    .terminal_rule
                    .is_some_and(|rule| !has_longer_rule && self.rules[rule].retain_bytes == 0);
                return if stable_terminal {
                    input.len()
                } else {
                    position
                };
            }

            if let Some((rule_index, matched_bytes)) = self.longest_rule(remaining) {
                let rule = &self.rules[rule_index];
                let next = position + matched_bytes - rule.retain_bytes;
                if next <= position {
                    return position;
                }
                position = next;
            } else {
                let ch = remaining
                    .chars()
                    .next()
                    .expect("position is before the input end");
                position += ch.len_utf8();
            }
        }
        input.len()
    }

    fn descendant_rules(&self, node: usize) -> &[CompiledRule] {
        let node = &self.nodes[node];
        if node.descendant_rule_count == 0 {
            return &[];
        }
        &self.rules
            [node.first_descendant_rule..node.first_descendant_rule + node.descendant_rule_count]
    }

    fn key<'a>(&'a self, rule: &CompiledRule) -> &'a str {
        self.text(rule.key)
    }

    fn readings<'a>(&'a self, rule: &CompiledRule) -> impl Iterator<Item = &'a str> + 'a {
        self.reading_ranges(rule).map(|range| self.text(range))
    }

    fn reading_ranges<'a>(&'a self, rule: &CompiledRule) -> impl Iterator<Item = TextRange> + 'a {
        self.readings[rule.first_reading..rule.first_reading + rule.reading_count]
            .iter()
            .copied()
    }

    fn text(&self, range: TextRange) -> &str {
        &self.text[range.start..range.start + range.len]
    }
}

fn extend_confirmed_outputs(
    table: &CompiledTable,
    input: &str,
    start: usize,
    end: usize,
    prefixes: &[String],
) -> Option<Vec<String>> {
    debug_assert!(start <= end);
    debug_assert!(input.is_char_boundary(start));
    debug_assert!(input.is_char_boundary(end));
    let confirmed_input = &input[..end];
    let mut outputs = Vec::<String>::new();
    let mut output_bytes = 0usize;
    let mut overflow = false;
    for prefix in prefixes {
        let mut output = prefix.clone();
        let completed =
            visit_exact_from(table, confirmed_input, start, &mut output, &mut |value| {
                if outputs.iter().any(|known| known == value) {
                    return Ok::<_, ()>(true);
                }
                if outputs.len() == MAX_INCREMENTAL_PREFIX_OUTPUTS
                    || output_bytes.saturating_add(value.len())
                        > MAX_INCREMENTAL_PREFIX_OUTPUT_BYTES
                {
                    overflow = true;
                    return Ok(false);
                }
                output_bytes += value.len();
                outputs.push(value.to_owned());
                Ok(true)
            })
            .expect("the confirmed-prefix collector is infallible");
        if !completed || overflow {
            return None;
        }
    }
    (!outputs.is_empty()).then_some(outputs)
}

fn insert_confirmed_prefix(entries: &mut VecDeque<ConfirmedPrefix>, entry: ConfirmedPrefix) {
    if let Some(index) = entries.iter().position(|known| known.input == entry.input) {
        entries.remove(index);
    }
    entries.push_back(entry);
    while entries.len() > MAX_INCREMENTAL_PREFIXES {
        entries.pop_front();
    }
}

fn incremental_payload_bytes(cache: &IncrementalCache) -> usize {
    cache.entries.capacity() * std::mem::size_of::<ConfirmedPrefix>()
        + cache
            .entries
            .iter()
            .map(|entry| {
                entry.input.capacity()
                    + entry.outputs.capacity() * std::mem::size_of::<String>()
                    + entry.outputs.iter().map(String::capacity).sum::<usize>()
            })
            .sum::<usize>()
}

fn append_text(text: &mut String, value: &str) -> TextRange {
    let range = TextRange {
        start: text.len(),
        len: value.len(),
    };
    text.push_str(value);
    range
}

fn register_descendant(node: &mut BuildingNode, rule: usize) {
    node.first_descendant_rule = node.first_descendant_rule.min(rule);
    node.descendant_rule_count += 1;
}

#[derive(Debug, Default)]
pub(crate) struct RomajiScratch {
    output: String,
    seen_predictions: Vec<PredictionParts>,
}

#[derive(Debug, Clone, Copy)]
struct PredictionParts {
    first: TextRange,
    second: Option<TextRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PredictionKind {
    Exact,
    Completed,
}

fn visit_exact_from<E>(
    table: &CompiledTable,
    input: &str,
    position: usize,
    output: &mut String,
    visit: &mut impl FnMut(&str) -> Result<bool, E>,
) -> Result<bool, E> {
    if position == input.len() {
        return visit(output);
    }
    let remaining = &input[position..];
    if let Some((rule_index, matched_bytes)) = table.longest_rule(remaining) {
        let rule = &table.rules[rule_index];
        let next = position + matched_bytes - rule.retain_bytes;
        for reading in table.readings(rule) {
            let previous_len = output.len();
            output.push_str(reading);
            if !visit_exact_from(table, input, next, output, visit)? {
                output.truncate(previous_len);
                return Ok(false);
            }
            output.truncate(previous_len);
        }
        return Ok(true);
    }

    let ch = remaining
        .chars()
        .next()
        .expect("position is before input end");
    let previous_len = output.len();
    output.push(ch);
    let completed = visit_exact_from(table, input, position + ch.len_utf8(), output, visit)?;
    output.truncate(previous_len);
    Ok(completed)
}

fn visit_predictive_from<E>(
    table: &CompiledTable,
    input: &str,
    position: usize,
    output: &mut String,
    seen: &mut Vec<PredictionParts>,
    visit: &mut impl FnMut(&str, PredictionKind) -> Result<bool, E>,
) -> Result<bool, E> {
    if position == input.len() {
        return visit(output, PredictionKind::Exact);
    }
    let remaining = &input[position..];
    if let Some(node_index) = table.prefix_node(remaining) {
        let node = &table.nodes[node_index];
        let retained_only_terminal = node.descendant_rule_count == 1
            && node
                .terminal_rule
                .is_some_and(|rule| table.rules[rule].retain_bytes > 0);
        let should_complete = !retained_only_terminal;
        if should_complete {
            seen.clear();
            for rule in table.descendant_rules(node_index) {
                for reading_range in table.reading_ranges(rule) {
                    let previous_len = output.len();
                    output.push_str(table.text(reading_range));
                    let completed = if rule.retain_bytes == 0 {
                        let kind = if table.key(rule).len() == remaining.len() {
                            PredictionKind::Exact
                        } else {
                            PredictionKind::Completed
                        };
                        if register_prediction(
                            table,
                            seen,
                            PredictionParts {
                                first: reading_range,
                                second: None,
                            },
                        ) {
                            visit(output, kind)?
                        } else {
                            true
                        }
                    } else {
                        let key = table.key(rule);
                        let retained = &key[key.len() - rule.retain_bytes..];
                        visit_retained_completion(
                            table,
                            retained,
                            reading_range,
                            output,
                            seen,
                            visit,
                        )?
                    };
                    output.truncate(previous_len);
                    if !completed {
                        return Ok(false);
                    }
                }
            }
            return Ok(true);
        }
    }

    if let Some((rule_index, matched_bytes)) = table.longest_rule(remaining) {
        let rule = &table.rules[rule_index];
        let next = position + matched_bytes - rule.retain_bytes;
        for reading in table.readings(rule) {
            let previous_len = output.len();
            output.push_str(reading);
            if !visit_predictive_from(table, input, next, output, seen, visit)? {
                output.truncate(previous_len);
                return Ok(false);
            }
            output.truncate(previous_len);
        }
        return Ok(true);
    }

    let ch = remaining
        .chars()
        .next()
        .expect("position is before input end");
    let previous_len = output.len();
    output.push(ch);
    let completed =
        visit_predictive_from(table, input, position + ch.len_utf8(), output, seen, visit)?;
    output.truncate(previous_len);
    Ok(completed)
}

fn visit_retained_completion<E>(
    table: &CompiledTable,
    retained: &str,
    first: TextRange,
    output: &mut String,
    seen: &mut Vec<PredictionParts>,
    visit: &mut impl FnMut(&str, PredictionKind) -> Result<bool, E>,
) -> Result<bool, E> {
    let Some(node) = table.prefix_node(retained) else {
        return Ok(true);
    };
    for rule in table
        .descendant_rules(node)
        .iter()
        .filter(|rule| rule.retain_bytes == 0)
    {
        for reading_range in table.reading_ranges(rule) {
            let prediction = PredictionParts {
                first,
                second: Some(reading_range),
            };
            if !register_prediction(table, seen, prediction) {
                continue;
            }
            let previous_len = output.len();
            output.push_str(table.text(reading_range));
            let completed = visit(output, PredictionKind::Completed)?;
            output.truncate(previous_len);
            if !completed {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn register_prediction(
    table: &CompiledTable,
    seen: &mut Vec<PredictionParts>,
    prediction: PredictionParts,
) -> bool {
    if seen
        .iter()
        .any(|known| prediction_text_eq(table, *known, prediction))
    {
        false
    } else {
        seen.push(prediction);
        true
    }
}

fn prediction_text_eq(
    table: &CompiledTable,
    left: PredictionParts,
    right: PredictionParts,
) -> bool {
    let byte_len =
        |parts: PredictionParts| parts.first.len + parts.second.map_or(0, |second| second.len);
    if byte_len(left) != byte_len(right) {
        return false;
    }
    let bytes = |parts: PredictionParts| {
        table.text(parts.first).bytes().chain(
            parts
                .second
                .into_iter()
                .flat_map(|part| table.text(part).bytes()),
        )
    };
    bytes(left).eq(bytes(right))
}

// Kept in source form so user rules and the standard rules compile through the
// same implementation. This is rustmigemo's MIT-licensed standard table.
#[rustfmt::skip]
const STANDARD_RULES: &[(&str, &str, usize)] = &[
    ("-", "ー", 0), ("~", "〜", 0), (".", "。", 0), (",", "、", 0),
    ("z/", "・", 0), ("z.", "…", 0), ("z,", "‥", 0), ("zh", "←", 0),
    ("zj", "↓", 0), ("zk", "↑", 0), ("zl", "→", 0), ("z-", "〜", 0),
    ("z[", "『", 0), ("z]", "』", 0), ("[", "「", 0), ("]", "」", 0),
    ("va", "ゔぁ", 0), ("vi", "ゔぃ", 0), ("vu", "ゔ", 0), ("ve", "ゔぇ", 0),
    ("vo", "ゔぉ", 0), ("vya", "ゔゃ", 0), ("vyi", "ゔぃ", 0), ("vyu", "ゔゅ", 0),
    ("vye", "ゔぇ", 0), ("vyo", "ゔょ", 0),
    ("qq", "っ", 1), ("vv", "っ", 1), ("ll", "っ", 1), ("xx", "っ", 1),
    ("kk", "っ", 1), ("gg", "っ", 1), ("ss", "っ", 1), ("zz", "っ", 1),
    ("jj", "っ", 1), ("tt", "っ", 1), ("dd", "っ", 1), ("hh", "っ", 1),
    ("ff", "っ", 1), ("bb", "っ", 1), ("pp", "っ", 1), ("mm", "っ", 1),
    ("yy", "っ", 1), ("rr", "っ", 1), ("ww", "っ", 1), ("www", "w", 2),
    ("cc", "っ", 1),
    ("kya", "きゃ", 0), ("kyi", "きぃ", 0), ("kyu", "きゅ", 0),
    ("kye", "きぇ", 0), ("kyo", "きょ", 0),
    ("gya", "ぎゃ", 0), ("gyi", "ぎぃ", 0), ("gyu", "ぎゅ", 0),
    ("gye", "ぎぇ", 0), ("gyo", "ぎょ", 0),
    ("sya", "しゃ", 0), ("syi", "しぃ", 0), ("syu", "しゅ", 0),
    ("sye", "しぇ", 0), ("syo", "しょ", 0),
    ("sha", "しゃ", 0), ("shi", "し", 0), ("shu", "しゅ", 0),
    ("she", "しぇ", 0), ("sho", "しょ", 0),
    ("zya", "じゃ", 0), ("zyi", "じぃ", 0), ("zyu", "じゅ", 0),
    ("zye", "じぇ", 0), ("zyo", "じょ", 0),
    ("tya", "ちゃ", 0), ("tyi", "ちぃ", 0), ("tyu", "ちゅ", 0),
    ("tye", "ちぇ", 0), ("tyo", "ちょ", 0),
    ("cha", "ちゃ", 0), ("chi", "ち", 0), ("chu", "ちゅ", 0),
    ("che", "ちぇ", 0), ("cho", "ちょ", 0),
    ("cya", "ちゃ", 0), ("cyi", "ちぃ", 0), ("cyu", "ちゅ", 0),
    ("cye", "ちぇ", 0), ("cyo", "ちょ", 0),
    ("dya", "ぢゃ", 0), ("dyi", "ぢぃ", 0), ("dyu", "ぢゅ", 0),
    ("dye", "ぢぇ", 0), ("dyo", "ぢょ", 0),
    ("tsa", "つぁ", 0), ("tsi", "つぃ", 0), ("tse", "つぇ", 0),
    ("tso", "つぉ", 0),
    ("tha", "てゃ", 0), ("thi", "てぃ", 0), ("t'i", "てぃ", 0),
    ("thu", "てゅ", 0), ("the", "てぇ", 0), ("tho", "てょ", 0),
    ("t'yu", "てゅ", 0),
    ("dha", "でゃ", 0), ("dhi", "でぃ", 0), ("d'i", "でぃ", 0),
    ("dhu", "でゅ", 0), ("dhe", "でぇ", 0), ("dho", "でょ", 0),
    ("d'yu", "でゅ", 0),
    ("twa", "とぁ", 0), ("twi", "とぃ", 0), ("twu", "とぅ", 0),
    ("twe", "とぇ", 0), ("two", "とぉ", 0), ("t'u", "とぅ", 0),
    ("dwa", "どぁ", 0), ("dwi", "どぃ", 0), ("dwu", "どぅ", 0),
    ("dwe", "どぇ", 0), ("dwo", "どぉ", 0), ("d'u", "どぅ", 0),
    ("nya", "にゃ", 0), ("nyi", "にぃ", 0), ("nyu", "にゅ", 0),
    ("nye", "にぇ", 0), ("nyo", "にょ", 0),
    ("hya", "ひゃ", 0), ("hyi", "ひぃ", 0), ("hyu", "ひゅ", 0),
    ("hye", "ひぇ", 0), ("hyo", "ひょ", 0),
    ("bya", "びゃ", 0), ("byi", "びぃ", 0), ("byu", "びゅ", 0),
    ("bye", "びぇ", 0), ("byo", "びょ", 0),
    ("pya", "ぴゃ", 0), ("pyi", "ぴぃ", 0), ("pyu", "ぴゅ", 0),
    ("pye", "ぴぇ", 0), ("pyo", "ぴょ", 0),
    ("fa", "ふぁ", 0), ("fi", "ふぃ", 0), ("fu", "ふ", 0),
    ("fe", "ふぇ", 0), ("fo", "ふぉ", 0),
    ("fya", "ふゃ", 0), ("fyu", "ふゅ", 0), ("fyo", "ふょ", 0),
    ("hwa", "ふぁ", 0), ("hwi", "ふぃ", 0), ("hwe", "ふぇ", 0),
    ("hwo", "ふぉ", 0), ("hwyu", "ふゅ", 0),
    ("mya", "みゃ", 0), ("myi", "みぃ", 0), ("myu", "みゅ", 0),
    ("mye", "みぇ", 0), ("myo", "みょ", 0),
    ("rya", "りゃ", 0), ("ryi", "りぃ", 0), ("ryu", "りゅ", 0),
    ("rye", "りぇ", 0), ("ryo", "りょ", 0),
    ("n'", "ん", 0), ("nn", "ん", 0), ("n", "ん", 0), ("xn", "ん", 0),
    ("a", "あ", 0), ("i", "い", 0), ("u", "う", 0), ("wu", "う", 0),
    ("e", "え", 0), ("o", "お", 0),
    ("xa", "ぁ", 0), ("xi", "ぃ", 0), ("xu", "ぅ", 0),
    ("xe", "ぇ", 0), ("xo", "ぉ", 0),
    ("la", "ぁ", 0), ("li", "ぃ", 0), ("lu", "ぅ", 0),
    ("le", "ぇ", 0), ("lo", "ぉ", 0),
    ("lyi", "ぃ", 0), ("xyi", "ぃ", 0), ("lye", "ぇ", 0),
    ("xye", "ぇ", 0), ("ye", "いぇ", 0),
    ("ka", "か", 0), ("ki", "き", 0), ("ku", "く", 0),
    ("ke", "け", 0), ("ko", "こ", 0),
    ("xka", "ヵ", 0), ("xke", "ヶ", 0), ("lka", "ヵ", 0),
    ("lke", "ヶ", 0),
    ("ga", "が", 0), ("gi", "ぎ", 0), ("gu", "ぐ", 0),
    ("ge", "げ", 0), ("go", "ご", 0),
    ("sa", "さ", 0), ("si", "し", 0), ("su", "す", 0),
    ("se", "せ", 0), ("so", "そ", 0),
    ("ca", "か", 0), ("ci", "し", 0), ("cu", "く", 0),
    ("ce", "せ", 0), ("co", "こ", 0),
    ("qa", "くぁ", 0), ("qi", "くぃ", 0), ("qu", "く", 0),
    ("qe", "くぇ", 0), ("qo", "くぉ", 0),
    ("kwa", "くぁ", 0), ("kwi", "くぃ", 0), ("kwu", "くぅ", 0),
    ("kwe", "くぇ", 0), ("kwo", "くぉ", 0),
    ("gwa", "ぐぁ", 0), ("gwi", "ぐぃ", 0), ("gwu", "ぐぅ", 0),
    ("gwe", "ぐぇ", 0), ("gwo", "ぐぉ", 0),
    ("za", "ざ", 0), ("zi", "じ", 0), ("zu", "ず", 0),
    ("ze", "ぜ", 0), ("zo", "ぞ", 0),
    ("ja", "じゃ", 0), ("ji", "じ", 0), ("ju", "じゅ", 0),
    ("je", "じぇ", 0), ("jo", "じょ", 0),
    ("jya", "じゃ", 0), ("jyi", "じぃ", 0), ("jyu", "じゅ", 0),
    ("jye", "じぇ", 0), ("jyo", "じょ", 0),
    ("ta", "た", 0), ("ti", "ち", 0), ("tu", "つ", 0),
    ("tsu", "つ", 0), ("te", "て", 0), ("to", "と", 0),
    ("da", "だ", 0), ("di", "ぢ", 0), ("du", "づ", 0),
    ("de", "で", 0), ("do", "ど", 0),
    ("xtu", "っ", 0), ("xtsu", "っ", 0), ("ltu", "っ", 0),
    ("ltsu", "っ", 0),
    ("na", "な", 0), ("ni", "に", 0), ("nu", "ぬ", 0),
    ("ne", "ね", 0), ("no", "の", 0),
    ("ha", "は", 0), ("hi", "ひ", 0), ("hu", "ふ", 0),
    ("fu", "ふ", 0), ("he", "へ", 0), ("ho", "ほ", 0),
    ("ba", "ば", 0), ("bi", "び", 0), ("bu", "ぶ", 0),
    ("be", "べ", 0), ("bo", "ぼ", 0),
    ("pa", "ぱ", 0), ("pi", "ぴ", 0), ("pu", "ぷ", 0),
    ("pe", "ぺ", 0), ("po", "ぽ", 0),
    ("ma", "ま", 0), ("mi", "み", 0), ("mu", "む", 0),
    ("me", "め", 0), ("mo", "も", 0),
    ("xya", "ゃ", 0), ("lya", "ゃ", 0), ("ya", "や", 0),
    ("wyi", "ゐ", 0), ("xyu", "ゅ", 0), ("lyu", "ゅ", 0),
    ("yu", "ゆ", 0), ("wye", "ゑ", 0), ("xyo", "ょ", 0),
    ("lyo", "ょ", 0), ("yo", "よ", 0),
    ("ra", "ら", 0), ("ri", "り", 0), ("ru", "る", 0),
    ("re", "れ", 0), ("ro", "ろ", 0),
    ("xwa", "ゎ", 0), ("lwa", "ゎ", 0), ("wa", "わ", 0),
    ("wi", "うぃ", 0), ("we", "うぇ", 0), ("wo", "を", 0),
    ("wha", "うぁ", 0), ("whi", "うぃ", 0), ("whu", "う", 0),
    ("whe", "うぇ", 0), ("who", "うぉ", 0),
];

static STANDARD_REVERSE: OnceLock<ReverseIndex> = OnceLock::new();

#[derive(Clone, Copy)]
struct ReverseRule {
    key: &'static str,
    reading: &'static str,
}

struct ReverseIndex {
    by_first: BTreeMap<char, Vec<ReverseRule>>,
}

impl ReverseIndex {
    fn build() -> Self {
        let mut by_first = BTreeMap::<char, Vec<ReverseRule>>::new();
        for &(key, reading, retain_bytes) in STANDARD_RULES {
            if retain_bytes != 0
                || !key.bytes().all(|byte| byte.is_ascii_alphabetic())
                || !reading.chars().all(is_hiragana)
            {
                continue;
            }
            let first = reading
                .chars()
                .next()
                .expect("standard reading is nonempty");
            by_first
                .entry(first)
                .or_default()
                .push(ReverseRule { key, reading });
        }
        Self { by_first }
    }

    fn choose(&self, input: &str, style: RomanizationStyle) -> Option<ReverseRule> {
        let first = input.chars().next()?;
        let bucket = self.by_first.get(&first)?;
        let longest = bucket
            .iter()
            .filter(|rule| input.starts_with(rule.reading))
            .map(|rule| rule.reading.len())
            .max()?;
        bucket
            .iter()
            .filter(|rule| input.starts_with(rule.reading) && rule.reading.len() == longest)
            .min_by_key(|rule| {
                let following = input[rule.reading.len()..].chars().next();
                (
                    key_preference(style, rule.reading, rule.key, following),
                    rule.key.len(),
                    rule.key,
                )
            })
            .copied()
    }
}

#[derive(Clone, Copy)]
enum RomanizationStyle {
    Ime,
    Conventional,
}

fn romanize_with_style(
    reading: &str,
    index: &ReverseIndex,
    style: RomanizationStyle,
) -> Option<RomanizedReading> {
    let mut text = String::with_capacity(reading.len());
    let mut spans = Vec::new();
    let mut position = 0;
    while position < reading.len() {
        let suffix = &reading[position..];
        let ch = suffix.chars().next()?;
        if ch.is_ascii_alphabetic() {
            append_roman_chunk(&mut text, &mut spans, position..position + 1, &suffix[..1]);
            position += 1;
            continue;
        }
        if !is_hiragana(ch) {
            return None;
        }
        if ch == 'っ' {
            let after_sokuon = &suffix[ch.len_utf8()..];
            if let Some(next) = index.choose(after_sokuon, style) {
                let first = next.key.as_bytes()[0];
                if first.is_ascii_alphabetic()
                    && !matches!(
                        first.to_ascii_lowercase(),
                        b'a' | b'e' | b'i' | b'n' | b'o' | b'u'
                    )
                {
                    let doubled = format!("{}{}", char::from(first), next.key);
                    let consumed = ch.len_utf8() + next.reading.len();
                    append_roman_chunk(
                        &mut text,
                        &mut spans,
                        position..position + consumed,
                        &doubled,
                    );
                    position += consumed;
                    continue;
                }
            }
        }
        let rule = index.choose(suffix, style)?;
        let consumed = rule.reading.len();
        append_roman_chunk(
            &mut text,
            &mut spans,
            position..position + consumed,
            rule.key,
        );
        position += consumed;
    }
    Some(RomanizedReading { text, spans })
}

fn append_roman_chunk(
    text: &mut String,
    spans: &mut Vec<RomajiConversionSpan>,
    reading_byte_range: Range<usize>,
    chunk: &str,
) {
    let start = text.len();
    text.push_str(chunk);
    spans.push(RomajiConversionSpan {
        reading_byte_range,
        roman_byte_range: start..text.len(),
    });
}

fn is_hiragana(ch: char) -> bool {
    matches!(ch as u32, 0x3041..=0x3096)
}

fn key_preference(
    style: RomanizationStyle,
    reading: &str,
    key: &str,
    following: Option<char>,
) -> u8 {
    let preferred = preferred_key(style, reading, following);
    if preferred == Some(key) {
        return 0;
    }
    let other = match style {
        RomanizationStyle::Ime => RomanizationStyle::Conventional,
        RomanizationStyle::Conventional => RomanizationStyle::Ime,
    };
    if preferred_key(other, reading, following) == Some(key) {
        return 1;
    }
    if key.starts_with(['c', 'q', 'x', 'l']) {
        4
    } else if key.starts_with(['j', 'f', 'v']) {
        3
    } else {
        2
    }
}

fn preferred_key(
    style: RomanizationStyle,
    reading: &str,
    following: Option<char>,
) -> Option<&'static str> {
    if reading == "ん" {
        return Some(if following.is_some_and(ambiguous_after_n) {
            "nn"
        } else {
            "n"
        });
    }
    Some(match (style, reading) {
        (RomanizationStyle::Ime, "し") => "si",
        (RomanizationStyle::Conventional, "し") => "shi",
        (RomanizationStyle::Ime, "ち") => "ti",
        (RomanizationStyle::Conventional, "ち") => "chi",
        (RomanizationStyle::Ime, "つ") => "tu",
        (RomanizationStyle::Conventional, "つ") => "tsu",
        (RomanizationStyle::Ime, "ふ") => "hu",
        (RomanizationStyle::Conventional, "ふ") => "fu",
        (RomanizationStyle::Ime, "じ") => "zi",
        (RomanizationStyle::Conventional, "じ") => "ji",
        (RomanizationStyle::Ime, "しゃ") => "sya",
        (RomanizationStyle::Conventional, "しゃ") => "sha",
        (RomanizationStyle::Ime, "しゅ") => "syu",
        (RomanizationStyle::Conventional, "しゅ") => "shu",
        (RomanizationStyle::Ime, "しょ") => "syo",
        (RomanizationStyle::Conventional, "しょ") => "sho",
        (RomanizationStyle::Ime, "ちゃ") => "tya",
        (RomanizationStyle::Conventional, "ちゃ") => "cha",
        (RomanizationStyle::Ime, "ちゅ") => "tyu",
        (RomanizationStyle::Conventional, "ちゅ") => "chu",
        (RomanizationStyle::Ime, "ちょ") => "tyo",
        (RomanizationStyle::Conventional, "ちょ") => "cho",
        (RomanizationStyle::Ime, "じゃ") => "zya",
        (RomanizationStyle::Conventional, "じゃ") => "ja",
        (RomanizationStyle::Ime, "じゅ") => "zyu",
        (RomanizationStyle::Conventional, "じゅ") => "ju",
        (RomanizationStyle::Ime, "じょ") => "zyo",
        (RomanizationStyle::Conventional, "じょ") => "jo",
        _ => return None,
    })
}

fn ambiguous_after_n(ch: char) -> bool {
    matches!(
        ch,
        'あ' | 'い' | 'う' | 'え' | 'お' | 'や' | 'ゆ' | 'よ' | 'な' | 'に' | 'ぬ' | 'ね' | 'の'
    ) || matches!(
        ch.to_ascii_lowercase(),
        'a' | 'e' | 'i' | 'n' | 'o' | 'u' | 'y'
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[cfg(feature = "migemo")]
    use rustmigemo::migemo::romaji_processor::RomajiProcessor;

    use super::*;

    fn exact(table: &RomajiTable, input: &str) -> Vec<String> {
        let mut result = Vec::new();
        table
            .visit_exact(input, &mut RomajiScratch::default(), &mut |reading| {
                result.push(reading.to_owned());
                Ok::<_, ()>(true)
            })
            .expect("infallible visitor");
        result
    }

    fn predictive(table: &RomajiTable, input: &str) -> BTreeSet<String> {
        let mut result = BTreeSet::new();
        table
            .visit_predictive(input, &mut RomajiScratch::default(), &mut |reading, _| {
                result.insert(reading.to_owned());
                Ok::<_, ()>(true)
            })
            .expect("infallible visitor");
        result
    }

    #[cfg(feature = "migemo")]
    #[test]
    fn standard_exact_conversion_matches_rustmigemo() {
        let table = RomajiTable::standard();
        let reference = RomajiProcessor::new();
        for &(input, _, _) in STANDARD_RULES {
            assert_eq!(exact(&table, input), [reference.romaji_to_hiragana(input)]);
        }
        for input in ["kensaku", "atti", "att", "www", "kk", "konnichiha"] {
            assert_eq!(exact(&table, input), [reference.romaji_to_hiragana(input)]);
        }
    }

    #[test]
    fn standard_table_is_compiled_once_and_shared() {
        let first = RomajiTable::standard();
        let second = RomajiTable::standard();
        assert!(Arc::ptr_eq(&first.inner, &second.inner));
        assert!(first.incremental.is_none());
        assert!(second.incremental.is_none());
    }

    #[test]
    fn incremental_cache_reuses_only_a_confirmed_prefix() {
        let table = RomajiTable::standard().with_incremental_cache(true);
        table.clear_incremental_cache();

        let pending = predictive(&table, "kan");
        assert!(pending.contains("かん"));
        assert!(pending.contains("かに"));
        let first = table.incremental_diagnostics();
        assert_eq!(first.reused_input_bytes, 0);
        assert_eq!(first.newly_confirmed_input_bytes, 2);
        assert_eq!(first.unstable_input_bytes, 1);
        assert_eq!(first.cached_prefixes, 1);

        let resolved = predictive(&table, "kani");
        assert_eq!(resolved, BTreeSet::from(["かに".to_owned()]));
        assert!(!resolved.contains("かん"));
        let second = table.incremental_diagnostics();
        assert_eq!(second.cache_hits, first.cache_hits + 1);
        assert_eq!(second.reused_input_bytes, first.reused_input_bytes + 2);
        assert_eq!(
            second.newly_confirmed_input_bytes,
            first.newly_confirmed_input_bytes + 2
        );
        assert_eq!(second.unstable_input_bytes, first.unstable_input_bytes);

        table.clear_incremental_cache();
        assert!(predictive(&table, "sh").contains("し"));
        let unfinished = table.incremental_diagnostics();
        assert_eq!(unfinished.cached_prefixes, 0);
        assert_eq!(unfinished.newly_confirmed_input_bytes, 0);
        assert_eq!(unfinished.unstable_input_bytes, 2);
        assert_eq!(predictive(&table, "shi"), BTreeSet::from(["し".to_owned()]));
        let completed = table.incremental_diagnostics();
        assert_eq!(completed.reused_input_bytes, 0);
        assert_eq!(completed.newly_confirmed_input_bytes, 3);
    }

    #[test]
    fn incremental_cache_keeps_carried_sokuon_suffix_unstable() {
        let table = RomajiTable::standard().with_incremental_cache(true);
        table.clear_incremental_cache();

        assert_eq!(exact(&table, "tamitt"), ["たみっt"]);
        let pending = table.incremental_diagnostics();
        assert_eq!(pending.newly_confirmed_input_bytes, 4);
        assert_eq!(pending.unstable_input_bytes, 2);
        assert_eq!(exact(&table, "tamitti"), ["たみっち"]);
        let resolved = table.incremental_diagnostics();
        assert_eq!(resolved.reused_input_bytes, 4);
        assert_eq!(resolved.newly_confirmed_input_bytes, 7);
    }

    #[test]
    fn incremental_and_cold_conversion_agree_across_extension_and_backspace() {
        let incremental = RomajiTable::standard().with_incremental_cache(true);
        let cold = RomajiTable::standard();
        incremental.clear_incremental_cache();
        for input in [
            "sh",
            "sho",
            "shou",
            "shouk",
            "shouka",
            "shoukak",
            "shoukaki",
            "shoukakin",
            "shoukakina",
            "shoukakinai",
            "shoukakinaik",
            "shoukakinaika",
            "kan",
            "kani",
            "kan",
            "kan'",
            "tamitt",
            "tamitti",
        ] {
            cold.clear_incremental_cache();
            assert_eq!(exact(&incremental, input), exact(&cold, input), "{input}");
            cold.clear_incremental_cache();
            assert_eq!(
                predictive(&incremental, input),
                predictive(&cold, input),
                "{input}"
            );
        }
    }

    #[test]
    fn disabling_incremental_reuse_preserves_outputs_without_retaining_prefixes() {
        let enabled = RomajiTable::standard();
        let disabled = RomajiTable::standard().with_incremental_cache(false);
        for input in ["sh", "shi", "kan", "kani", "tamitt", "tamitti"] {
            assert_eq!(exact(&enabled, input), exact(&disabled, input), "{input}");
            assert_eq!(
                predictive(&enabled, input),
                predictive(&disabled, input),
                "{input}"
            );
        }
        assert_eq!(
            disabled.incremental_diagnostics(),
            RomajiIncrementalDiagnostics::default()
        );
    }

    #[test]
    fn incremental_cache_is_bounded_and_overflow_falls_back_to_full_conversion() {
        let table = RomajiTable::standard().with_incremental_cache(true);
        table.clear_incremental_cache();
        for input in ["a", "i", "u", "e", "o", "ka", "ki", "ku", "ke", "ko"] {
            assert!(!exact(&table, input).is_empty());
        }
        assert_eq!(
            table.incremental_diagnostics().cached_prefixes,
            MAX_INCREMENTAL_PREFIXES
        );

        let readings = (0..=MAX_INCREMENTAL_PREFIX_OUTPUTS)
            .map(|index| format!("候補{index}"))
            .collect::<Vec<_>>();
        let ambiguous = RomajiTableBuilder::empty()
            .add("a", readings.clone())
            .build()
            .expect("ambiguous table")
            .with_incremental_cache(true);
        assert_eq!(exact(&ambiguous, "a"), readings);
        let diagnostics = ambiguous.incremental_diagnostics();
        assert_eq!(diagnostics.cache_overflows, 1);
        assert_eq!(diagnostics.cached_prefixes, 0);
    }

    #[test]
    fn reverse_standard_rules_keep_ime_and_conventional_key_paths() {
        let table = RomajiTable::standard();
        for (reading, spellings) in [
            ("たみっち", &["tamitti", "tamicchi"][..]),
            ("しょうかきないか", &["syoukakinaika", "shoukakinaika"][..]),
            ("しちつふじ", &["sitituhuzi", "shichitsufuji"][..]),
            ("かんあ", &["kanna"][..]),
        ] {
            let variants = romanize_standard_reading(reading);
            let actual = variants
                .iter()
                .map(RomanizedReading::text)
                .collect::<Vec<_>>();
            assert_eq!(actual, spellings, "reading {reading}");
            for variant in variants {
                assert!(
                    exact(&table, variant.text()).contains(&reading.to_owned()),
                    "{} must reach {reading}",
                    variant.text()
                );
                assert_eq!(
                    variant.spans().first().unwrap().reading_byte_range().start,
                    0
                );
                assert_eq!(
                    variant.spans().last().unwrap().reading_byte_range().end,
                    reading.len()
                );
                assert_eq!(
                    variant.spans().last().unwrap().roman_byte_range().end,
                    variant.text().len()
                );
            }
        }
    }

    #[test]
    fn mozc_carried_tch_and_small_kana_keys_are_exact_ime_paths() {
        let table = RomajiTable::standard();
        for (key, expected) in [
            ("tamitti", "たみっち"),
            ("tamitchi", "たみっち"),
            ("taxtumi", "たっみ"),
            ("taltumi", "たっみ"),
        ] {
            assert_eq!(exact(&table, key), [expected], "key {key}");
        }
    }

    #[test]
    fn reverse_standard_rules_keep_latin_suffix_but_reject_protected_characters() {
        let variants = romanize_standard_reading("とうきょうCT");
        assert_eq!(
            variants
                .iter()
                .map(RomanizedReading::text)
                .collect::<Vec<_>>(),
            ["toukyouCT"]
        );
        for reading in ["とうきょう2mg", "とうきょう+C++", "ビール", "長音ー"] {
            assert!(romanize_standard_reading(reading).is_empty(), "{reading}");
        }
    }

    #[test]
    fn every_standard_kana_rule_has_a_forward_valid_reverse_spelling() {
        let table = RomajiTable::standard();
        let readings = STANDARD_RULES
            .iter()
            .filter(|(_, reading, _)| reading.chars().all(is_hiragana))
            .map(|(_, reading, _)| *reading)
            .collect::<BTreeSet<_>>();
        for reading in readings {
            let variants = romanize_standard_reading(reading);
            assert!(!variants.is_empty(), "reading {reading}");
            for variant in variants {
                assert!(
                    exact(&table, variant.text()).contains(&reading.to_owned()),
                    "{} must produce {reading}",
                    variant.text()
                );
            }
        }
    }

    #[cfg(feature = "migemo")]
    #[test]
    fn standard_predictive_conversion_matches_rustmigemo() {
        let table = RomajiTable::standard();
        let reference = RomajiProcessor::new();
        let prefixes = STANDARD_RULES
            .iter()
            .flat_map(|(key, _, _)| {
                key.char_indices()
                    .map(|(offset, ch)| key[..offset + ch.len_utf8()].to_owned())
            })
            .chain(
                ["kiku", "kky", "denk", "kensaku"]
                    .into_iter()
                    .map(str::to_owned),
            )
            .collect::<BTreeSet<_>>();
        let mut mismatches = Vec::new();
        for input in prefixes {
            let prediction = reference
                .romaji_to_hiragana_predictively(&input.encode_utf16().collect::<Vec<_>>());
            let expected = prediction
                .suffixes
                .into_iter()
                .map(|suffix| {
                    let mut full = prediction.prefix.clone();
                    full.extend(suffix);
                    String::from_utf16(&full).expect("reference emits UTF-16")
                })
                .collect::<BTreeSet<_>>();
            let actual = predictive(&table, &input);
            if actual != expected {
                mismatches.push((input, actual, expected));
            }
        }
        assert!(mismatches.is_empty(), "mismatches: {mismatches:#?}");
    }

    #[test]
    fn prediction_marks_only_completed_input_as_a_prefix() {
        let table = RomajiTable::standard();
        for (input, expected_kind) in [
            ("kensaku", PredictionKind::Exact),
            ("kensak", PredictionKind::Completed),
        ] {
            let mut kinds = Vec::new();
            table
                .visit_predictive(input, &mut RomajiScratch::default(), &mut |_, kind| {
                    kinds.push(kind);
                    Ok::<_, ()>(true)
                })
                .expect("infallible visitor");
            assert!(!kinds.is_empty(), "input: {input:?}");
            assert!(
                kinds.iter().all(|kind| *kind == expected_kind),
                "input: {input:?}, kinds: {kinds:?}"
            );
        }
    }

    #[test]
    fn predictive_conversion_emits_each_reading_once() {
        let table = RomajiTable::standard();
        let mut readings = Vec::new();
        table
            .visit_predictive("s", &mut RomajiScratch::default(), &mut |reading, _| {
                readings.push(reading.to_owned());
                Ok::<_, ()>(true)
            })
            .expect("infallible visitor");

        let unique = readings.iter().collect::<BTreeSet<_>>();
        assert_eq!(readings.len(), unique.len());
        assert_eq!(
            readings.iter().filter(|reading| *reading == "しゃ").count(),
            1
        );
        assert_eq!(
            readings.iter().filter(|reading| *reading == "し").count(),
            1
        );
    }

    #[test]
    fn a_new_custom_rule_predicts_its_only_completion() {
        let table = RomajiTableBuilder::empty()
            .add("qzx", ["かすたむ"])
            .build()
            .expect("custom table");
        assert_eq!(
            predictive(&table, "qz"),
            BTreeSet::from(["かすたむ".to_owned()])
        );
    }

    #[test]
    fn custom_rules_add_replace_remove_and_choose_the_longest_key() {
        let table = RomajiTableBuilder::standard()
            .replace("SI", ["すぃ", "し"])
            .add("qz", ["かすたむ"])
            .remove("shi")
            .build()
            .expect("custom table");

        assert_eq!(exact(&table, "si"), ["すぃ", "し"]);
        assert_eq!(exact(&table, "qz"), ["かすたむ"]);
        // Removing the longest `shi` rule still allows the remaining `hi` rule.
        assert_eq!(exact(&table, "shi"), ["sひ"]);

        let longest = RomajiTableBuilder::empty()
            .add("a", ["短"])
            .add("ab", ["長"])
            .build()
            .expect("custom table");
        assert_eq!(exact(&longest, "ab"), ["長"]);
    }

    #[test]
    fn alternatives_form_a_lazy_cartesian_product_and_preserve_standard_carry() {
        let alternatives = RomajiTableBuilder::empty()
            .add("a", ["あ", "ぁ"])
            .add("b", ["ぶ", "び"])
            .build()
            .expect("custom table");
        assert_eq!(exact(&alternatives, "ab"), ["あぶ", "あび", "ぁぶ", "ぁび"]);

        let sokuon = RomajiTableBuilder::standard()
            .replace("kk", ["っ", "ッ"])
            .build()
            .expect("custom table");
        assert_eq!(exact(&sokuon, "kka"), ["っか", "ッか"]);
    }

    #[test]
    fn direct_kana_and_mixed_input_pass_through_between_romaji_segments() {
        let table = RomajiTable::standard();
        assert_eq!(exact(&table, "かな"), ["かな"]);
        assert_eq!(exact(&table, "東京tokyo"), ["東京ときょ"]);
        assert_eq!(exact(&table, "kan'i"), ["かんい"]);
    }

    #[test]
    fn builder_rejects_rules_that_cannot_produce_a_reading() {
        assert_eq!(
            RomajiTableBuilder::empty()
                .add("", ["あ"])
                .build()
                .expect_err("empty key"),
            RomajiTableError::EmptyKey
        );
        assert_eq!(
            RomajiTableBuilder::empty()
                .add("a", std::iter::empty::<String>())
                .build()
                .expect_err("missing reading"),
            RomajiTableError::NoReadings {
                key: "a".to_owned()
            }
        );
    }

    #[test]
    fn visitor_stops_without_materializing_remaining_candidates() {
        let table = RomajiTableBuilder::empty()
            .add("a", ["あ", "ぁ", "ア"])
            .build()
            .expect("custom table");
        let mut visits = 0;
        let completed = table
            .visit_exact("a", &mut RomajiScratch::default(), &mut |_| {
                visits += 1;
                Ok::<_, ()>(false)
            })
            .expect("infallible visitor");
        assert!(!completed);
        assert_eq!(visits, 1);
    }
}
