use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
#[cfg(feature = "migemo")]
use std::path::Path;

use crate::model::{InterpretationKind, TransformationReason};
use crate::romaji::{PredictionKind, RomajiScratch, RomajiTable, ime_romaji_byte_at};

const MAX_STANDALONE_PREDICTIONS: usize = 32;
const MAX_KANA_MORA_VARIANTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion<'a> {
    text: Cow<'a, str>,
    kind: InterpretationKind,
    additional_cost: u32,
    reason: Option<TransformationReason>,
}

/// A bounded expansion DAG whose labelled edges can be attached directly to
/// the compiled query graph. This keeps dictionary segment alternatives
/// shared instead of materializing every completed-string product.
///
/// This is an extension point for [`JapaneseExpander`] implementations. Most
/// callers only need [`JapaneseExpander::expand`].
#[doc(hidden)]
#[derive(Debug)]
pub struct SharedExpansion {
    pub(crate) states: Vec<SharedExpansionState>,
}

#[derive(Debug)]
pub(crate) struct SharedExpansionState {
    pub(crate) edges: Vec<SharedExpansionEdge>,
    pub(crate) accepting: Option<SharedExpansionAcceptance>,
}

#[derive(Debug)]
pub(crate) struct SharedExpansionEdge {
    pub(crate) text: String,
    pub(crate) to: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SharedExpansionAcceptance {
    pub(crate) kind: InterpretationKind,
    pub(crate) cost: u32,
    pub(crate) reason: Option<TransformationReason>,
}

impl SharedExpansion {
    pub(crate) fn has_exact_interpretation(&self) -> bool {
        self.states.iter().any(|state| {
            state.accepting.is_some_and(|accepting| {
                matches!(
                    accepting.kind,
                    InterpretationKind::DictionaryExact | InterpretationKind::Kana
                )
            })
        })
    }

    pub(crate) fn add_cost_and_reason(
        &mut self,
        additional_cost: u32,
        reason: TransformationReason,
    ) {
        for state in &mut self.states {
            if let Some(accepting) = &mut state.accepting {
                accepting.cost = accepting.cost.saturating_add(additional_cost);
                accepting.reason = Some(reason);
            }
        }
    }

    pub(crate) fn retain_dictionary_exact(&mut self) -> bool {
        let mut retained = false;
        for state in &mut self.states {
            if state
                .accepting
                .is_some_and(|accepting| accepting.kind != InterpretationKind::DictionaryExact)
            {
                state.accepting = None;
            }
            retained |= state.accepting.is_some();
        }
        retained
    }

    pub(crate) fn contains_ascii_letters(&self) -> bool {
        self.states
            .iter()
            .flat_map(|state| &state.edges)
            .any(|edge| edge.text.bytes().any(|byte| byte.is_ascii_alphabetic()))
    }
}

impl<'a> Expansion<'a> {
    #[must_use]
    pub fn borrowed(text: &'a str, kind: InterpretationKind) -> Self {
        Self {
            text: Cow::Borrowed(text),
            kind,
            additional_cost: 0,
            reason: None,
        }
    }

    #[must_use]
    pub fn owned(text: String, kind: InterpretationKind) -> Self {
        Self {
            text: Cow::Owned(text),
            kind,
            additional_cost: 0,
            reason: None,
        }
    }

    #[must_use]
    pub const fn additional_cost(mut self, cost: u32) -> Self {
        self.additional_cost = cost;
        self
    }

    #[must_use]
    pub const fn reason(mut self, reason: TransformationReason) -> Self {
        self.reason = Some(reason);
        self
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn kind(&self) -> InterpretationKind {
        self.kind
    }

    #[must_use]
    pub const fn cost(&self) -> u32 {
        self.additional_cost
    }

    #[must_use]
    pub const fn transformation_reason(&self) -> Option<TransformationReason> {
        self.reason
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpansionError {
    message: String,
}

impl ExpansionError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ExpansionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for ExpansionError {}

/// Produces Japanese interpretations without exposing a particular dictionary.
///
/// The callback returns `false` when the compiler's expansion budget is full.
/// Implementations must stop emitting at that point.
pub trait JapaneseExpander: Send + Sync + fmt::Debug + 'static {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError>;

    /// Query compilation may receive shared expansion DAGs in addition to
    /// ordinary complete strings. The default preserves existing expander
    /// behavior. Implementations with combinatorial segment alternatives can
    /// override this to avoid enumerating complete strings.
    #[doc(hidden)]
    fn expand_for_query(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        _emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        self.expand(term, emit)
    }

    /// Emits only shared routes that are independent of
    /// [`Self::shared_mixed_kana_segments`]. Query compilation calls this when
    /// the mixed IME route already replaces ordinary complete-string expansion.
    #[doc(hidden)]
    fn shared_expansions_for_query(
        &self,
        _term: &str,
        _emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        Ok(())
    }

    /// A mixed literal/romaji term can retain rule alternatives as ordered
    /// segments. The query compiler joins them in a DAG without enumerating
    /// complete strings. Other expanders may keep their existing path API.
    fn shared_mixed_kana_segments<'a>(&'a self, _term: &'a str) -> Option<Vec<Vec<&'a str>>> {
        None
    }

    fn generation(&self) -> u64 {
        0
    }

    /// Known retained payload bytes, excluding allocator and tree-node
    /// overhead. `None` means the backend cannot expose its memory layout.
    fn retained_payload_bytes(&self) -> Option<usize> {
        None
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LiteralOnly;

impl JapaneseExpander for LiteralOnly {
    fn expand(
        &self,
        _term: &str,
        _emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        Ok(())
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        Some(0)
    }
}

/// Dictionary-free IME romaji interpretation for candidate kana readings.
///
/// The query compiler always keeps the original literal. Complete ASCII
/// romaji terms of at least three characters are converted, while `nn` and
/// `n'` explicitly complete a shorter moraic-n. A pending `n` or a two-letter
/// IME prefix such as `sh` emits bounded, penalized predictions. Other short
/// Latin terms, numbers, and symbols stay on the literal path.
#[derive(Debug, Clone)]
pub struct RomanKanaExpander {
    table: RomajiTable,
    reading_variants: ReadingVariants,
}

impl Default for RomanKanaExpander {
    fn default() -> Self {
        Self::standard()
    }
}

impl RomanKanaExpander {
    #[must_use]
    pub fn standard() -> Self {
        Self {
            table: RomajiTable::standard(),
            reading_variants: ReadingVariants::COMMON.max_omitted_long_vowels(2),
        }
    }

    #[must_use]
    pub fn with_table(table: RomajiTable) -> Self {
        Self {
            table,
            reading_variants: ReadingVariants::COMMON.max_omitted_long_vowels(2),
        }
    }

    #[must_use]
    pub const fn with_reading_variants(mut self, variants: ReadingVariants) -> Self {
        self.reading_variants = variants;
        self
    }
}

impl JapaneseExpander for RomanKanaExpander {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        let character_count = term.chars().count();
        let pending_moraic_n = term.eq_ignore_ascii_case("n");
        let standalone_long_mark = term == "-";
        if character_count < 2 && !pending_moraic_n && !standalone_long_mark {
            return Ok(());
        }
        if !term.char_indices().all(|(position, ch)| {
            (ch.is_ascii() && crate::romaji::ime_romaji_byte_at(term.as_bytes(), position))
                || is_marked_long_vowel(ch)
        }) {
            visit_mixed_roman_kana(&self.table, term, emit)?;
            return Ok(());
        }
        let lower = if !term.chars().any(char::is_uppercase) {
            Cow::Borrowed(term)
        } else {
            Cow::Owned(term.to_lowercase())
        };
        let variants = standalone_bounded_variants(&lower, self.reading_variants);
        let exact = character_count >= 2 || matches!(lower.as_ref(), "nn" | "n'" | "-");
        let spelling_bound = spelling_variant_bound(&lower, variants).max(usize::from(exact));
        let kana_mora_budget = MAX_KANA_MORA_VARIANTS.min(
            variants
                .max_generated_spellings
                .saturating_sub(spelling_bound),
        );
        let mut spelling = String::with_capacity(lower.len());
        let mut kana_mora_scratch = KanaMoraScratch::new(lower.len(), kana_mora_budget);
        let mut scratch = RomajiScratch::default();
        let mut predictions = 0usize;
        let flow =
            variants.visit_spellings(&lower, &mut spelling, &mut |spelling, cost, variant| {
                if exact
                    && !self
                        .table
                        .visit_exact(spelling, &mut scratch, &mut |reading| {
                            if reading.chars().all(is_hiragana_mora_char) {
                                if !emit(apply_reading_variant(
                                    Expansion::borrowed(reading, InterpretationKind::Kana),
                                    cost,
                                    variant,
                                )) {
                                    return Ok::<_, ExpansionError>(false);
                                }
                                Ok(visit_kana_mora_variants(
                                    reading,
                                    cost,
                                    variants,
                                    variant,
                                    &mut kana_mora_scratch,
                                    &mut |text, cost, reason| {
                                        emit(
                                            Expansion::borrowed(text, InterpretationKind::Kana)
                                                .additional_cost(cost)
                                                .reason(reason),
                                        )
                                    },
                                ))
                            } else {
                                Ok(true)
                            }
                        })?
                {
                    return Ok(false);
                }
                self.table
                    .visit_predictive(spelling, &mut scratch, &mut |reading, prediction| {
                        if prediction == PredictionKind::Exact {
                            return Ok(true);
                        }
                        if predictions == MAX_STANDALONE_PREDICTIONS {
                            return Ok(false);
                        }
                        predictions += 1;
                        Ok(emit(apply_reading_variant(
                            Expansion::borrowed(reading, InterpretationKind::DictionaryPrefix)
                                .reason(TransformationReason::Prediction),
                            cost,
                            variant,
                        )))
                    })
            })?;
        if flow == SpellingFlow::LimitReached {
            return Err(spelling_limit_error(variants));
        }
        visit_ascii_prefixed_kana(&self.table, &lower, emit)?;
        Ok(())
    }

    fn shared_mixed_kana_segments<'a>(&'a self, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
        mixed_kana_segments(&self.table, term)
    }

    fn generation(&self) -> u64 {
        5
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        Some(self.table.retained_payload_bytes() + std::mem::size_of::<ReadingVariants>())
    }
}

fn is_marked_long_vowel(ch: char) -> bool {
    matches!(
        ch,
        'ā' | 'â'
            | 'ī'
            | 'î'
            | 'ū'
            | 'û'
            | 'ē'
            | 'ê'
            | 'ō'
            | 'ô'
            | 'Ā'
            | 'Â'
            | 'Ī'
            | 'Î'
            | 'Ū'
            | 'Û'
            | 'Ē'
            | 'Ê'
            | 'Ō'
            | 'Ô'
    )
}

/// Keep the exact IME path available even for vowel-rich Latin names. Optional
/// paths are limited to two omissions and a finite spelling count before any
/// expansion is emitted, so one search cannot fail after publishing a partial
/// set of alternatives.
fn standalone_bounded_variants(term: &str, configured: ReadingVariants) -> ReadingVariants {
    let chars = term.chars().count();
    if chars > 64 {
        return ReadingVariants::NONE;
    }
    let allow_short_omission = chars >= 5 && has_palatalized_ime_syllable(term);
    let configured = if chars < 7 && !allow_short_omission {
        configured.omitted_long_vowels(false)
    } else {
        configured
    };
    for omissions in (0..=configured.max_omitted_long_vowels.min(2)).rev() {
        let candidate = configured.max_omitted_long_vowels(omissions);
        if spelling_variant_bound(term, candidate) <= candidate.max_generated_spellings {
            return candidate;
        }
    }
    ReadingVariants::NONE
}

fn has_palatalized_ime_syllable(term: &str) -> bool {
    term.as_bytes().windows(3).any(|window| {
        matches!(
            window[0],
            b'k' | b'g'
                | b's'
                | b'z'
                | b't'
                | b'd'
                | b'n'
                | b'h'
                | b'b'
                | b'p'
                | b'm'
                | b'r'
                | b'f'
        ) && window[1] == b'y'
            && matches!(window[2], b'a' | b'u' | b'o')
    })
}

fn spelling_variant_bound(term: &str, variants: ReadingVariants) -> usize {
    if !variants.omitted_long_vowels && !variants.marked_long_vowels {
        return 0;
    }
    let limit = variants.max_generated_spellings.saturating_add(1);
    let mut counts = [1usize, 0, 0];
    for (position, ch) in term.char_indices() {
        if variants.marked_long_vowels
            && let Some(spellings) = marked_long_vowel_spellings(ch)
        {
            for count in &mut counts {
                *count = count.saturating_mul(spellings.len()).min(limit);
            }
            continue;
        }
        let mut next = counts;
        if variants.omitted_long_vowels {
            let end = position + ch.len_utf8();
            let choices = omitted_long_vowel_extensions(term, position, end, ch).len();
            for omitted in 0..variants.max_omitted_long_vowels.min(2) {
                next[omitted + 1] = next[omitted + 1]
                    .saturating_add(counts[omitted].saturating_mul(choices))
                    .min(limit);
            }
        }
        counts = next;
    }
    counts.into_iter().fold(0usize, usize::saturating_add)
}

#[derive(Debug, Clone, Copy)]
struct KanaMoraEdit {
    start: usize,
    end: usize,
    replacement: &'static str,
    cost: u32,
    reason: TransformationReason,
}

struct KanaMoraScratch {
    remaining_budget: usize,
    buffer: String,
    edits: Vec<KanaMoraEdit>,
}

impl KanaMoraScratch {
    fn new(reading_capacity: usize, remaining_budget: usize) -> Self {
        Self {
            remaining_budget,
            buffer: String::with_capacity(reading_capacity),
            edits: Vec::new(),
        }
    }
}

fn visit_kana_mora_variants(
    reading: &str,
    base_cost: u32,
    variants: ReadingVariants,
    spelling_variant: bool,
    scratch: &mut KanaMoraScratch,
    visit: &mut dyn for<'variant> FnMut(&'variant str, u32, TransformationReason) -> bool,
) -> bool {
    if scratch.remaining_budget == 0
        || spelling_variant
        || !reading.chars().all(is_hiragana_mora_char)
        || (!variants.kana_long_marks && !variants.omitted_sokuon && !variants.small_yoon)
    {
        return true;
    }
    scratch.edits.clear();
    let mut previous_char = None;
    let mut previous_vowel = None;
    for (position, ch) in reading.char_indices() {
        let vowel = kana_vowel(ch);
        if variants.kana_long_marks
            && previous_vowel
                .zip(vowel)
                .is_some_and(|(previous, current)| is_kana_long_vowel(previous, current))
        {
            scratch.edits.push(KanaMoraEdit {
                start: position,
                end: position + ch.len_utf8(),
                replacement: "ー",
                cost: ReadingVariants::KANA_LONG_MARK_COST,
                reason: TransformationReason::LongVowel,
            });
        }
        if variants.omitted_sokuon
            && previous_vowel.is_some()
            && previous_char != Some('っ')
            && is_sokuon_onset(ch)
        {
            scratch.edits.push(KanaMoraEdit {
                start: position,
                end: position,
                replacement: "っ",
                cost: ReadingVariants::OMITTED_SOKUON_COST,
                reason: TransformationReason::Sokuon,
            });
        }
        if variants.small_yoon
            && previous_char.is_some_and(is_yoon_base)
            && let Some(replacement) = small_yoon(ch)
        {
            scratch.edits.push(KanaMoraEdit {
                start: position,
                end: position + ch.len_utf8(),
                replacement,
                cost: ReadingVariants::SMALL_YOON_COST,
                reason: TransformationReason::SmallKana,
            });
        }
        previous_char = Some(ch);
        previous_vowel = vowel;
    }

    for index in 0..scratch.edits.len() {
        let edit = scratch.edits[index];
        if scratch.remaining_budget == 0 {
            return true;
        }
        write_kana_mora_variant(reading, &[edit], &mut scratch.buffer);
        scratch.remaining_budget -= 1;
        if !visit(
            &scratch.buffer,
            base_cost.saturating_add(edit.cost),
            edit.reason,
        ) {
            return false;
        }
    }
    for left in 0..scratch.edits.len() {
        for right in left + 1..scratch.edits.len() {
            let first = scratch.edits[left];
            let second = scratch.edits[right];
            if first.reason != second.reason || first.end > second.start {
                continue;
            }
            if scratch.remaining_budget == 0 {
                return true;
            }
            write_kana_mora_variant(reading, &[first, second], &mut scratch.buffer);
            scratch.remaining_budget -= 1;
            if !visit(
                &scratch.buffer,
                base_cost
                    .saturating_add(first.cost)
                    .saturating_add(second.cost),
                first.reason,
            ) {
                return false;
            }
        }
    }
    true
}

/// Longest pure-ASCII term read as an English word followed by romaji.
const MAX_ASCII_PREFIXED_TERM_BYTES: usize = 32;
/// Bounds the readings of all splits of one term.
const MAX_ASCII_PREFIXED_EXPANSIONS: usize = 128;
/// A split reading ranks after reading the whole term as romaji.
const ASCII_PREFIXED_COST: u32 = 1;

/// Reads a pure-ASCII term as Latin letters followed by romaji, for text
/// that writes a word in Latin letters right before Japanese: `gnukeisiki`
/// as `gnuけいしき` (GNU形式 read as GNUけいしき) and `gohyoujun` as
/// `goひょうじゅん`. Every split leaves at least one letter on each side; the
/// romaji side goes through TABLE (exact readings, then the readings of an
/// unfinished last syllable), so a custom table applies to it too.
fn visit_ascii_prefixed_kana(
    table: &RomajiTable,
    term: &str,
    emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
) -> Result<bool, ExpansionError> {
    if term.len() < 3
        || term.len() > MAX_ASCII_PREFIXED_TERM_BYTES
        || !term.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return Ok(true);
    }
    let lower = term.to_ascii_lowercase();
    let mut scratch = RomajiScratch::default();
    let mut text = String::with_capacity(lower.len() * 3);
    let mut emitted = 0usize;
    for split in 1..lower.len() {
        let (prefix, rest) = lower.split_at(split);
        let mut push = |reading: &str, kind: InterpretationKind| -> Result<bool, ExpansionError> {
            if reading.is_empty() || !reading.chars().all(is_hiragana_mora_char) {
                return Ok(true);
            }
            if emitted == MAX_ASCII_PREFIXED_EXPANSIONS {
                return Ok(false);
            }
            emitted += 1;
            text.clear();
            text.push_str(prefix);
            text.push_str(reading);
            Ok(emit(
                Expansion::borrowed(&text, kind).additional_cost(ASCII_PREFIXED_COST),
            ))
        };
        if !table.visit_exact(rest, &mut scratch, &mut |reading| {
            push(reading, InterpretationKind::Kana)
        })? {
            return Ok(emitted < MAX_ASCII_PREFIXED_EXPANSIONS);
        }
        if !table.visit_predictive(rest, &mut scratch, &mut |reading, prediction| {
            if prediction == PredictionKind::Exact {
                return Ok(true);
            }
            push(reading, InterpretationKind::DictionaryPrefix)
        })? {
            return Ok(emitted < MAX_ASCII_PREFIXED_EXPANSIONS);
        }
    }
    Ok(true)
}

fn is_hiragana_mora_char(ch: char) -> bool {
    matches!(ch as u32, 0x3041..=0x3096 | 0x30FC)
}

fn write_kana_mora_variant(reading: &str, edits: &[KanaMoraEdit], buffer: &mut String) {
    buffer.clear();
    buffer.reserve(reading.len().saturating_add(edits.len() * 'っ'.len_utf8()));
    let mut copied = 0usize;
    for edit in edits {
        buffer.push_str(&reading[copied..edit.start]);
        buffer.push_str(edit.replacement);
        copied = edit.end;
    }
    buffer.push_str(&reading[copied..]);
}

fn is_sokuon_onset(ch: char) -> bool {
    matches!(
        ch,
        'か' | 'き'
            | 'く'
            | 'け'
            | 'こ'
            | 'さ'
            | 'し'
            | 'す'
            | 'せ'
            | 'そ'
            | 'た'
            | 'ち'
            | 'つ'
            | 'て'
            | 'と'
            | 'ぱ'
            | 'ぴ'
            | 'ぷ'
            | 'ぺ'
            | 'ぽ'
    )
}

fn is_yoon_base(ch: char) -> bool {
    matches!(
        ch,
        'き' | 'ぎ' | 'し' | 'じ' | 'ち' | 'ぢ' | 'に' | 'ひ' | 'び' | 'ぴ' | 'み' | 'り'
    )
}

fn small_yoon(ch: char) -> Option<&'static str> {
    match ch {
        'や' => Some("ゃ"),
        'ゆ' => Some("ゅ"),
        'よ' => Some("ょ"),
        _ => None,
    }
}

fn is_kana_long_vowel(previous: char, current: char) -> bool {
    match previous {
        'a' => current == 'a',
        'i' => current == 'i',
        'u' => current == 'u',
        'e' => matches!(current, 'e' | 'i'),
        'o' => matches!(current, 'o' | 'u'),
        _ => false,
    }
}

fn kana_vowel(ch: char) -> Option<char> {
    match ch {
        'ぁ' | 'あ' | 'か' | 'が' | 'さ' | 'ざ' | 'た' | 'だ' | 'な' | 'は' | 'ば' | 'ぱ'
        | 'ま' | 'ゃ' | 'や' | 'ら' | 'ゎ' | 'わ' | 'ゕ' => Some('a'),
        'ぃ' | 'い' | 'き' | 'ぎ' | 'し' | 'じ' | 'ち' | 'ぢ' | 'に' | 'ひ' | 'び' | 'ぴ'
        | 'み' | 'り' | 'ゐ' => Some('i'),
        'ぅ' | 'う' | 'く' | 'ぐ' | 'す' | 'ず' | 'つ' | 'づ' | 'ぬ' | 'ふ' | 'ぶ' | 'ぷ'
        | 'む' | 'ゅ' | 'ゆ' | 'る' | 'ゔ' => Some('u'),
        'ぇ' | 'え' | 'け' | 'げ' | 'せ' | 'ぜ' | 'て' | 'で' | 'ね' | 'へ' | 'べ' | 'ぺ'
        | 'め' | 'れ' | 'ゑ' | 'ゖ' => Some('e'),
        'ぉ' | 'お' | 'こ' | 'ご' | 'そ' | 'ぞ' | 'と' | 'ど' | 'の' | 'ほ' | 'ぼ' | 'ぽ'
        | 'も' | 'ょ' | 'よ' | 'ろ' | 'を' => Some('o'),
        _ => None,
    }
}

const MAX_MIXED_ROMAN_SEGMENT_VARIANTS: usize = 256;
const MAX_MIXED_ROMAN_PATHS: usize = 4_096;

/// The segment options borrow rule text and source literal spans. Neither a
/// full romanization nor a full mixed candidate is constructed here.
fn mixed_kana_segments<'a>(table: &'a RomajiTable, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
    if !term.chars().any(is_han)
        || term
            .char_indices()
            .any(|(position, ch)| ch.is_ascii() && !ime_romaji_byte_at(term.as_bytes(), position))
    {
        return None;
    }
    let mut parts = Vec::new();
    let mut converted = 0usize;
    let mut offset = 0usize;
    while offset < term.len() {
        let ascii = ime_romaji_byte_at(term.as_bytes(), offset);
        let start = offset;
        while offset < term.len() && ime_romaji_byte_at(term.as_bytes(), offset) == ascii {
            let ch = term[offset..]
                .chars()
                .next()
                .expect("offset is before the end of a term");
            offset += ch.len_utf8();
        }
        let text = &term[start..offset];
        if ascii && text.len() >= 3 {
            let lower = text.to_ascii_lowercase();
            parts.extend(table.exact_kana_segments(&lower)?);
            converted += 1;
        } else if ascii || text.chars().all(|ch| is_han(ch) || is_search_kana(ch)) {
            parts.push(vec![text]);
        } else {
            return None;
        }
    }
    (converted != 0).then_some(parts)
}

/// Direct expansion callers still receive complete paths, under an explicit
/// budget. QueryCompiler uses `shared_mixed_kana_segments` instead.
fn visit_mixed_roman_kana(
    table: &RomajiTable,
    term: &str,
    emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
) -> Result<bool, ExpansionError> {
    let Some(parts) = mixed_kana_segments(table, term) else {
        return Ok(true);
    };
    let mut path_count = 1usize;
    for alternatives in &parts {
        if alternatives.len() > MAX_MIXED_ROMAN_SEGMENT_VARIANTS {
            return Err(ExpansionError::new(
                "mixed romaji segment exceeded its explicit variant budget",
            ));
        }
        path_count = path_count.saturating_mul(alternatives.len());
        if path_count > MAX_MIXED_ROMAN_PATHS {
            return Err(ExpansionError::new(
                "mixed romaji term exceeded its explicit path budget",
            ));
        }
    }
    let mut output = String::with_capacity(term.len());
    Ok(emit_mixed_input_paths(&parts, 0, &mut output, emit))
}

fn emit_mixed_input_paths(
    parts: &[Vec<&str>],
    index: usize,
    output: &mut String,
    emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
) -> bool {
    if index == parts.len() {
        return emit(Expansion::borrowed(output, InterpretationKind::Kana));
    }
    let prior = output.len();
    let complete = parts[index].iter().all(|alternative| {
        output.push_str(alternative);
        let complete = emit_mixed_input_paths(parts, index + 1, output, emit);
        output.truncate(prior);
        complete
    });
    output.truncate(prior);
    complete
}

pub(crate) fn is_han(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3007 | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
            | 0x20000..=0x2FA1F
    )
}

fn is_search_kana(ch: char) -> bool {
    matches!(ch as u32, 0x3041..=0x3096 | 0x30A1..=0x30FA | 0x30FC)
}

#[cfg(test)]
mod mixed_input_tests {
    use super::*;
    use crate::romaji::RomajiTableBuilder;

    /// The readings of QUERY, without those that keep an ASCII prefix.
    fn expansions(expander: &impl JapaneseExpander, query: &str) -> Vec<String> {
        all_expansions(expander, query)
            .into_iter()
            .filter(|text| !text.starts_with(|ch: char| ch.is_ascii_alphabetic()))
            .collect()
    }

    fn all_expansions(expander: &impl JapaneseExpander, query: &str) -> Vec<String> {
        let mut result = Vec::new();
        expander
            .expand(query, &mut |value| {
                result.push(value.text().to_owned());
                true
            })
            .expect("mixed input expansion");
        result
    }

    #[test]
    fn an_ascii_word_may_run_into_the_reading_of_the_next() {
        // GNU形式 reads GNUけいしき, Go標準 Goひょうじゅん.
        let expander = RomanKanaExpander::standard();
        let all = all_expansions(&expander, "gnukeisiki");
        assert!(all.iter().any(|text| text == "gnuけいしき"), "{all:?}");
        let all = all_expansions(&expander, "gohyou");
        assert!(all.iter().any(|text| text == "goひょう"), "{all:?}");
        // Every prefix: the last letter is a kana in progress.
        let all = all_expansions(&expander, "gnuk");
        assert!(all.iter().any(|text| text == "gnuけ"), "{all:?}");
        // Neither short words nor ones with other characters are split.
        assert!(
            all_expansions(&expander, "go")
                .iter()
                .all(|text| text == "ご")
        );
        assert!(
            !all_expansions(&expander, "gnu2kei")
                .iter()
                .any(|text| text.starts_with("gnu"))
        );
    }

    #[test]
    fn mixed_roman_runs_keep_unknown_han_literal_and_accept_hybrid_ime_keys() {
        let expander = RomanKanaExpander::standard();
        let paths = expansions(&expander, "konkai𪚥shiti");
        assert_eq!(paths, vec!["こんかい𪚥しち"]);
        assert_eq!(expansions(&expander, "消化器naika"), vec!["消化器ないか"]);
        assert!(expansions(&expander, "konkai𪚥20mg").is_empty());
        assert!(expansions(&expander, "foo𪚥bar").is_empty());
    }

    #[test]
    fn ime_n_apostrophe_keeps_a_distinct_kana_path_in_pure_and_mixed_input() {
        let expander = RomanKanaExpander::standard();
        assert_eq!(expansions(&expander, "kan'i"), vec!["かんい"]);
        assert_eq!(expansions(&expander, "kani"), vec!["かに"]);
        assert_eq!(expansions(&expander, "今回kan'i"), vec!["今回かんい"]);
        assert!(expansions(&expander, "kan't").is_empty());
    }

    #[test]
    fn standalone_pending_keys_are_predictions_while_explicit_n_is_exact() {
        let expander = RomanKanaExpander::standard();
        for (query, expected) in [("n", ["な", "に"]), ("sh", ["し", "しゃ"])] {
            let mut predicted = Vec::new();
            expander
                .expand(query, &mut |value| {
                    assert_eq!(value.kind(), InterpretationKind::DictionaryPrefix);
                    assert_eq!(
                        value.transformation_reason(),
                        Some(TransformationReason::Prediction)
                    );
                    predicted.push(value.text().to_owned());
                    true
                })
                .expect("bounded prediction");
            assert!(predicted.len() <= MAX_STANDALONE_PREDICTIONS);
            for reading in expected {
                assert!(
                    predicted.iter().any(|value| value == reading),
                    "{query}: {predicted:?}"
                );
            }
        }
        assert_eq!(expansions(&expander, "nn"), vec!["ん"]);
        assert_eq!(expansions(&expander, "n'"), vec!["ん"]);
        assert_eq!(expansions(&expander, "-"), vec!["ー"]);
        assert_eq!(expansions(&expander, "bi-ru"), vec!["びーる"]);
        // A complete two-letter syllable is read as kana like a longer one, so
        // typing `ho`, `hoz`, `hozo` keeps reaching ほぞん at every step.
        assert_eq!(expansions(&expander, "go"), vec!["ご"]);
    }

    #[test]
    fn standalone_long_vowel_path_is_weighted_and_short_keys_stay_exact() {
        let expander = RomanKanaExpander::standard();
        for (query, expected_cost, reading) in [
            ("syokaki", 5, "しょうかき"),
            ("syoukaki", 0, "しょうかき"),
            ("tokyo", 10, "とうきょう"),
            ("tōkyō", 0, "とうきょう"),
        ] {
            let mut readings = Vec::new();
            expander
                .expand(query, &mut |value| {
                    if value.text() == reading {
                        readings.push((value.cost(), value.transformation_reason()));
                    }
                    true
                })
                .expect("standalone long vowel");
            let reason =
                (expected_cost > 0 || query == "tōkyō").then_some(TransformationReason::LongVowel);
            assert!(
                readings.contains(&(expected_cost, reason)),
                "{query}: {readings:?}"
            );
        }
        assert_eq!(expansions(&expander, "kan'i"), vec!["かんい"]);
        assert_eq!(expansions(&expander, "kani"), vec!["かに"]);
        let exact_only = expander.with_reading_variants(ReadingVariants::NONE);
        assert!(
            !expansions(&exact_only, "syokaki")
                .iter()
                .any(|reading| reading == "しょうかき")
        );
    }

    #[test]
    fn written_kana_long_vowels_can_use_a_bounded_long_mark_path() {
        let expander = RomanKanaExpander::standard();
        for (query, expected, expected_cost) in [
            ("biiru", "びーる", 2),
            ("koohii", "こーひー", 4),
            ("kouhii", "こーひー", 4),
        ] {
            let mut outcomes = Vec::new();
            expander
                .expand(query, &mut |value| {
                    if value.text() == expected {
                        outcomes.push((value.cost(), value.transformation_reason()));
                    }
                    true
                })
                .expect("kana long mark");
            assert!(
                outcomes.contains(&(expected_cost, Some(TransformationReason::LongVowel))),
                "{query}: {outcomes:?}"
            );
        }
        assert!(
            !expansions(&expander, "biru")
                .iter()
                .any(|value| value == "びーる")
        );
        assert!(
            !expansions(
                &expander.with_reading_variants(ReadingVariants::NONE),
                "biiru"
            )
            .iter()
            .any(|value| value == "びーる")
        );
    }

    #[test]
    fn omitted_sokuon_and_large_yoon_have_separate_weighted_paths() {
        let expander = RomanKanaExpander::standard();
        for (query, expected, reason) in [
            ("gakou", "がっこう", TransformationReason::Sokuon),
            ("tamiti", "たみっち", TransformationReason::Sokuon),
            ("shiyou", "しょう", TransformationReason::SmallKana),
            ("kiyaku", "きゃく", TransformationReason::SmallKana),
        ] {
            let mut outcomes = Vec::new();
            expander
                .expand(query, &mut |value| {
                    if value.text() == expected {
                        outcomes.push((value.cost(), value.transformation_reason()));
                    }
                    true
                })
                .expect("bounded mora variant");
            assert!(
                outcomes.contains(&(4, Some(reason))),
                "{query}: {outcomes:?}"
            );
        }

        assert_eq!(expansions(&expander, "gakkou")[0], "がっこう");
        assert_eq!(expansions(&expander, "kya")[0], "きゃ");
        let strict = RomanKanaExpander::standard().with_reading_variants(ReadingVariants::NONE);
        for (query, prohibited) in [("gakou", "がっこう"), ("shiyou", "しょう")] {
            assert!(
                !expansions(&strict, query)
                    .iter()
                    .any(|value| value == prohibited),
                "{query}"
            );
        }
    }

    #[test]
    fn vowel_rich_literal_still_compiles_with_a_bounded_optional_route() {
        let term = "oto".repeat(20);
        let expander = RomanKanaExpander::standard();
        let mut generated = 0usize;
        let direct_reading = "おと".repeat(20);
        let mut direct = false;
        expander
            .expand(&term, &mut |value| {
                generated += 1;
                direct |= value.text() == direct_reading;
                true
            })
            .expect("bounded alternatives must keep direct conversion");
        assert!(direct);
        assert!(generated <= ReadingVariants::COMMON.max_generated_spellings);
        crate::query::QueryCompiler::new(expander)
            .compile(&term)
            .expect("long vowel-rich literal query");
    }

    #[test]
    fn ambiguous_custom_rules_hit_an_explicit_budget_before_path_enumeration() {
        let table = RomajiTableBuilder::empty()
            .add("x", ["あ", "い"])
            .build()
            .expect("two-reading custom rule");
        let expander = RomanKanaExpander::with_table(table);
        let error = expander
            .expand("xxxxxxx今xxxxxxx", &mut |_| true)
            .expect_err("the shared-path trial needs an explicit current budget");
        assert!(error.to_string().contains("path budget"));
    }
}

#[derive(Debug, Clone, Default)]
pub struct StaticExpander {
    entries: BTreeMap<String, Vec<StaticExpansion>>,
    generation: u64,
}

#[derive(Debug, Clone)]
struct StaticExpansion {
    text: String,
    kind: InterpretationKind,
    cost: u32,
}

impl StaticExpander {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with(
        mut self,
        term: impl Into<String>,
        text: impl Into<String>,
        kind: InterpretationKind,
    ) -> Self {
        self.entries
            .entry(term.into())
            .or_default()
            .push(StaticExpansion {
                text: text.into(),
                kind,
                cost: 0,
            });
        self.generation = self.generation.wrapping_add(1);
        self
    }

    #[must_use]
    pub fn with_cost(
        mut self,
        term: impl Into<String>,
        text: impl Into<String>,
        kind: InterpretationKind,
        cost: u32,
    ) -> Self {
        self.entries
            .entry(term.into())
            .or_default()
            .push(StaticExpansion {
                text: text.into(),
                kind,
                cost,
            });
        self.generation = self.generation.wrapping_add(1);
        self
    }
}

impl JapaneseExpander for StaticExpander {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        if let Some(entries) = self.entries.get(term) {
            for entry in entries {
                if !emit(Expansion::borrowed(&entry.text, entry.kind).additional_cost(entry.cost)) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        let mut bytes = std::mem::size_of::<Self>()
            + self.entries.len() * std::mem::size_of::<(String, Vec<StaticExpansion>)>();
        for (key, entries) in &self.entries {
            bytes += key.capacity() + entries.capacity() * std::mem::size_of::<StaticExpansion>();
            bytes += entries
                .iter()
                .map(|entry| entry.text.capacity())
                .sum::<usize>();
        }
        Some(bytes)
    }
}

/// Controls bounded reading variants around romaji conversion.
///
/// This is deliberately an in-memory value. Persisting user preferences is
/// the responsibility of the embedding application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingVariants {
    omitted_long_vowels: bool,
    marked_long_vowels: bool,
    kana_long_marks: bool,
    omitted_sokuon: bool,
    small_yoon: bool,
    max_omitted_long_vowels: usize,
    max_generated_spellings: usize,
}

impl ReadingVariants {
    const DEFAULT_MAX_GENERATED_SPELLINGS: usize = 256;
    pub(crate) const OMITTED_LONG_VOWEL_COST: u32 = 5;
    const KANA_LONG_MARK_COST: u32 = 2;
    const OMITTED_SOKUON_COST: u32 = 4;
    const SMALL_YOON_COST: u32 = 4;

    pub const NONE: Self = Self {
        omitted_long_vowels: false,
        marked_long_vowels: false,
        kana_long_marks: false,
        omitted_sokuon: false,
        small_yoon: false,
        max_omitted_long_vowels: 0,
        max_generated_spellings: 0,
    };

    pub const COMMON: Self = Self {
        omitted_long_vowels: true,
        marked_long_vowels: true,
        kana_long_marks: true,
        omitted_sokuon: true,
        small_yoon: true,
        max_omitted_long_vowels: usize::MAX,
        max_generated_spellings: Self::DEFAULT_MAX_GENERATED_SPELLINGS,
    };

    #[must_use]
    pub const fn omitted_long_vowels(mut self, enabled: bool) -> Self {
        self.omitted_long_vowels = enabled;
        if enabled && self.max_generated_spellings == 0 {
            self.max_generated_spellings = Self::DEFAULT_MAX_GENERATED_SPELLINGS;
        }
        self
    }

    #[must_use]
    pub const fn marked_long_vowels(mut self, enabled: bool) -> Self {
        self.marked_long_vowels = enabled;
        if enabled && self.max_generated_spellings == 0 {
            self.max_generated_spellings = Self::DEFAULT_MAX_GENERATED_SPELLINGS;
        }
        self
    }

    #[must_use]
    pub const fn kana_long_marks(mut self, enabled: bool) -> Self {
        self.kana_long_marks = enabled;
        if enabled && self.max_generated_spellings == 0 {
            self.max_generated_spellings = Self::DEFAULT_MAX_GENERATED_SPELLINGS;
        }
        self
    }

    #[must_use]
    pub const fn omitted_sokuon(mut self, enabled: bool) -> Self {
        self.omitted_sokuon = enabled;
        if enabled && self.max_generated_spellings == 0 {
            self.max_generated_spellings = Self::DEFAULT_MAX_GENERATED_SPELLINGS;
        }
        self
    }

    #[must_use]
    pub const fn small_yoon(mut self, enabled: bool) -> Self {
        self.small_yoon = enabled;
        if enabled && self.max_generated_spellings == 0 {
            self.max_generated_spellings = Self::DEFAULT_MAX_GENERATED_SPELLINGS;
        }
        self
    }

    /// Caps the number of omitted letters in one spelling. Explicitly
    /// written macrons and circumflexes do not consume this budget.
    #[must_use]
    pub const fn max_omitted_long_vowels(mut self, limit: usize) -> Self {
        self.max_omitted_long_vowels = limit;
        self
    }

    /// Bounds optional spelling candidates independently from the query
    /// expansion budget. Kana-side mora variants share any remaining capacity
    /// after the spelling paths have been reserved. Expansion fails explicitly
    /// rather than silently truncating spelling paths when this limit is
    /// exceeded.
    #[must_use]
    pub const fn max_generated_spellings(mut self, limit: usize) -> Self {
        self.max_generated_spellings = limit;
        self
    }

    fn visit_spellings<E>(
        self,
        term: &str,
        buffer: &mut String,
        visit: &mut impl FnMut(&str, u32, bool) -> Result<bool, E>,
    ) -> Result<SpellingFlow, E> {
        if !visit(term, 0, false)? {
            return Ok(SpellingFlow::VisitorStopped);
        }
        if !self.omitted_long_vowels && !self.marked_long_vowels {
            return Ok(SpellingFlow::Continue);
        }
        buffer.clear();
        buffer.reserve(term.len().saturating_mul(2));
        let mut generated = 0usize;
        visit_long_vowel_variants(
            term,
            0,
            SpellingPath::default(),
            self,
            buffer,
            &mut generated,
            visit,
        )
    }
}

impl Default for ReadingVariants {
    fn default() -> Self {
        Self::COMMON
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpellingFlow {
    Continue,
    LimitReached,
    VisitorStopped,
}

#[derive(Clone, Copy, Default)]
struct SpellingPath {
    extended: bool,
    cost: u32,
    omitted: usize,
}

impl SpellingPath {
    fn extend(self, additional_cost: u32, omitted: bool) -> Self {
        Self {
            extended: true,
            cost: self.cost.saturating_add(additional_cost),
            omitted: self.omitted + usize::from(omitted),
        }
    }
}

fn apply_reading_variant<'a>(expansion: Expansion<'a>, cost: u32, variant: bool) -> Expansion<'a> {
    apply_reading_reason(
        expansion,
        cost,
        variant.then_some(TransformationReason::LongVowel),
    )
}

fn apply_reading_reason(
    expansion: Expansion<'_>,
    cost: u32,
    reason: Option<TransformationReason>,
) -> Expansion<'_> {
    let has_explicit_reason = expansion.transformation_reason().is_some();
    let combined_cost = expansion.cost().saturating_add(cost);
    let expansion = expansion.additional_cost(combined_cost);
    if !has_explicit_reason && let Some(reason) = reason {
        return expansion.reason(reason);
    }
    expansion
}

fn spelling_limit_error(variants: ReadingVariants) -> ExpansionError {
    ExpansionError::new(format!(
        "long-vowel spelling generation exceeded its limit of {} candidates",
        variants.max_generated_spellings
    ))
}

fn visit_long_vowel_variants<E>(
    input: &str,
    position: usize,
    path: SpellingPath,
    variants: ReadingVariants,
    buffer: &mut String,
    generated: &mut usize,
    visit: &mut impl FnMut(&str, u32, bool) -> Result<bool, E>,
) -> Result<SpellingFlow, E> {
    if position == input.len() {
        if !path.extended {
            return Ok(SpellingFlow::Continue);
        }
        if *generated >= variants.max_generated_spellings {
            return Ok(SpellingFlow::LimitReached);
        }
        *generated += 1;
        return Ok(if visit(buffer, path.cost, true)? {
            SpellingFlow::Continue
        } else {
            SpellingFlow::VisitorStopped
        });
    }

    let ch = input[position..]
        .chars()
        .next()
        .expect("position is before input end");
    let next_position = position + ch.len_utf8();
    if variants.marked_long_vowels
        && let Some(spellings) = marked_long_vowel_spellings(ch)
    {
        for spelling in spellings {
            let previous_len = buffer.len();
            buffer.push_str(spelling);
            let flow = visit_long_vowel_variants(
                input,
                next_position,
                path.extend(0, false),
                variants,
                buffer,
                generated,
                visit,
            )?;
            if flow != SpellingFlow::Continue {
                buffer.truncate(previous_len);
                return Ok(flow);
            }
            buffer.truncate(previous_len);
        }
        return Ok(SpellingFlow::Continue);
    }

    let previous_len = buffer.len();
    buffer.push(ch);
    if variants.omitted_long_vowels && path.omitted < variants.max_omitted_long_vowels {
        for &extension in omitted_long_vowel_extensions(input, position, next_position, ch) {
            buffer.push(extension);
            let flow = visit_long_vowel_variants(
                input,
                next_position,
                path.extend(ReadingVariants::OMITTED_LONG_VOWEL_COST, true),
                variants,
                buffer,
                generated,
                visit,
            )?;
            if flow != SpellingFlow::Continue {
                buffer.truncate(previous_len);
                return Ok(flow);
            }
            buffer.truncate(previous_len + ch.len_utf8());
        }
    }
    let flow = visit_long_vowel_variants(
        input,
        next_position,
        path,
        variants,
        buffer,
        generated,
        visit,
    )?;
    buffer.truncate(previous_len);
    Ok(flow)
}

pub(crate) fn omitted_long_vowel_extensions(
    input: &str,
    position: usize,
    next_position: usize,
    vowel: char,
) -> &'static [char] {
    // An already-written long vowel is not an omitted one. Extending both
    // characters of ou/oo/ei/ee made ordinary place-name queries explode
    // before the candidate readings could be scored.
    let previous = input[..position].chars().next_back();
    let next = input[next_position..].chars().next();
    if previous.is_some_and(|previous| is_written_long_vowel(previous, vowel))
        || next.is_some_and(|next| is_written_long_vowel(vowel, next))
    {
        return &[];
    }
    match vowel {
        'a' => &['a'],
        'i' => &['i'],
        'u' => &['u'],
        'e' => &['i', 'e'],
        'o' => &['u', 'o'],
        _ => &[],
    }
}

fn is_written_long_vowel(left: char, right: char) -> bool {
    match left {
        'a' => right == 'a',
        'i' => right == 'i',
        'u' => right == 'u',
        'e' => matches!(right, 'e' | 'i'),
        'o' => matches!(right, 'o' | 'u'),
        _ => false,
    }
}

fn marked_long_vowel_spellings(vowel: char) -> Option<&'static [&'static str]> {
    match vowel {
        'ā' | 'â' => Some(&["aa"]),
        'ī' | 'î' => Some(&["ii"]),
        'ū' | 'û' => Some(&["uu"]),
        'ē' | 'ê' => Some(&["ei", "ee"]),
        'ō' | 'ô' => Some(&["ou", "oo"]),
        _ => None,
    }
}

/// Keep omitted-long-vowel spellings as a shared query DAG. The first layer
/// follows the input exactly; after the first omitted vowel is restored, all
/// later choices stay in the variant layer. This represents every spelling
/// without making their Cartesian product, and charges the spelling style
/// once rather than treating every omitted long vowel as a separate typo.
#[cfg(feature = "migemo")]
fn shared_omitted_long_vowel_spellings(
    term: &str,
    variants: ReadingVariants,
) -> Option<SharedExpansion> {
    if !variants.omitted_long_vowels
        || !term
            .char_indices()
            .all(|(position, ch)| ch.is_ascii() && ime_romaji_byte_at(term.as_bytes(), position))
    {
        return None;
    }

    let characters = term.char_indices().collect::<Vec<_>>();
    let character_count = characters.len();
    let exact_state = |position: usize| position;
    let variant_state = |position: usize| character_count + position;
    let mut states = (0..=character_count.saturating_mul(2))
        .map(|_| SharedExpansionState {
            edges: Vec::new(),
            accepting: None,
        })
        .collect::<Vec<_>>();
    let mut has_variant = false;

    for (index, &(position, ch)) in characters.iter().enumerate() {
        let next_position = characters
            .get(index + 1)
            .map_or(term.len(), |(next, _)| *next);
        let mut unchanged = String::new();
        unchanged.push(ch);
        states[exact_state(index)].edges.push(SharedExpansionEdge {
            text: unchanged.clone(),
            to: exact_state(index + 1),
        });
        if index > 0 {
            states[variant_state(index)]
                .edges
                .push(SharedExpansionEdge {
                    text: unchanged.clone(),
                    to: variant_state(index + 1),
                });
        }

        for &extension in omitted_long_vowel_extensions(term, position, next_position, ch) {
            has_variant = true;
            let mut restored = unchanged.clone();
            restored.push(extension);
            states[exact_state(index)].edges.push(SharedExpansionEdge {
                text: restored.clone(),
                to: variant_state(index + 1),
            });
            if index > 0 {
                states[variant_state(index)]
                    .edges
                    .push(SharedExpansionEdge {
                        text: restored,
                        to: variant_state(index + 1),
                    });
            }
        }
    }

    if !has_variant {
        return None;
    }
    states[exact_state(character_count)].accepting = Some(SharedExpansionAcceptance {
        kind: InterpretationKind::Kana,
        cost: 0,
        reason: Some(TransformationReason::Kana),
    });
    states[variant_state(character_count)].accepting = Some(SharedExpansionAcceptance {
        kind: InterpretationKind::Kana,
        cost: ReadingVariants::OMITTED_LONG_VOWEL_COST,
        reason: Some(TransformationReason::LongVowel),
    });

    let mut reachable = vec![false; states.len()];
    let mut pending = vec![0usize];
    reachable[0] = true;
    while let Some(state) = pending.pop() {
        for edge in &states[state].edges {
            if !reachable[edge.to] {
                reachable[edge.to] = true;
                pending.push(edge.to);
            }
        }
    }
    let mut remap = vec![usize::MAX; states.len()];
    let mut retained = Vec::with_capacity(reachable.iter().filter(|&&value| value).count());
    for (old, state) in states.into_iter().enumerate() {
        if reachable[old] {
            remap[old] = retained.len();
            retained.push(state);
        }
    }
    for state in &mut retained {
        state.edges.retain(|edge| reachable[edge.to]);
        for edge in &mut state.edges {
            edge.to = remap[edge.to];
        }
    }
    Some(SharedExpansion { states: retained })
}

#[cfg(feature = "migemo")]
fn should_share_omitted_long_vowel_spellings(term: &str, variants: ReadingVariants) -> bool {
    if !variants.omitted_long_vowels {
        return false;
    }
    let character_count = term.chars().count();
    let max_omitted = variants.max_omitted_long_vowels.min(character_count);
    let limit = variants.max_generated_spellings.saturating_add(2);
    let mut counts = vec![0usize; max_omitted + 1];
    counts[0] = 1;
    for (position, ch) in term.char_indices() {
        let end = position + ch.len_utf8();
        let choices = omitted_long_vowel_extensions(term, position, end, ch).len();
        if choices == 0 {
            continue;
        }
        for omitted in (0..max_omitted).rev() {
            counts[omitted + 1] = counts[omitted + 1]
                .saturating_add(counts[omitted].saturating_mul(choices))
                .min(limit);
        }
    }
    counts
        .into_iter()
        .fold(0usize, |total, count| {
            total.saturating_add(count).min(limit)
        })
        .saturating_sub(1)
        > variants.max_generated_spellings
}

#[cfg(feature = "migemo")]
mod migemo {
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::io::Cursor;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use rustmigemo::migemo::compact_dictionary::CompactDictionary;
    use rustmigemo::migemo::louds_trie::LoudsTrie;
    use thiserror::Error;
    use unicode_normalization::{UnicodeNormalization, is_nfc};

    use super::*;
    use crate::romaji::{RomajiScratch, RomajiTable};

    #[derive(Debug, Error)]
    pub enum MigemoError {
        #[error("failed to read dictionary: {0}")]
        Io(#[from] std::io::Error),
        #[error("rustmigemo rejected the dictionary data")]
        InvalidDictionary,
    }

    struct Backend {
        dictionary: CompactDictionary,
        safe_keys: SafeKeyTrie,
        romaji: RomajiTable,
        reading_variants: ReadingVariants,
        dictionary_segmentation: DictionarySegmentation,
        generation: u64,
    }

    /// A second, bounded view of the dictionary key trie. rustmigemo's
    /// `LoudsTrie::first_child` reads one bit past the end for an unknown key
    /// ending at a leaf. Its panic is caught by the adapter, but the panic
    /// hook still writes to stderr in an interactive finder. Check the
    /// reachable path before calling the upstream lookup.
    #[derive(Debug)]
    struct SafeKeyTrie(LoudsTrie);

    impl SafeKeyTrie {
        fn child(&self, node: usize, character: u16) -> Option<usize> {
            let trie = &self.0;
            let bits = &trie.bit_vector;
            if node == 0 || node >= trie.edges.len() {
                return None;
            }
            let child_bit = bits.select(node, false).checked_add(1)?;
            if child_bit >= bits.size() || !bits.get(child_bit) {
                return None;
            }
            let first_child = bits.rank(child_bit, true).checked_add(1)?;
            let edge_bit = bits.select(first_child, true);
            let end_bit = bits.next_clear_bit(edge_bit).min(bits.size());
            let child_count = end_bit.saturating_sub(edge_bit);
            let last_child = first_child.checked_add(child_count)?;
            let edges = trie.edges.get(first_child..last_child)?;
            let index = edges.binary_search(&character).ok()?;
            Some(first_child + index)
        }

        fn node_for(&self, key: &[u16]) -> Option<usize> {
            let mut node = 1usize;
            for &character in key {
                node = self.child(node, character)?;
            }
            Some(node)
        }

        fn contains(&self, key: &[u16]) -> bool {
            self.node_for(key).is_some()
        }
    }

    impl fmt::Debug for Backend {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Backend")
                .field("generation", &self.generation)
                .finish_non_exhaustive()
        }
    }

    #[derive(Debug)]
    pub struct RustMigemo {
        inner: Backend,
    }

    /// Controls bounded, ordered dictionary segmentation after romaji conversion.
    ///
    /// [`Self::TWO_PART`] preserves the original two-key, two-scalar minimum.
    /// [`Self::LATTICE`] admits two to four ordered keys, including a one-scalar
    /// component, and retains the alternatives as a shared query DAG.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DictionarySegmentation {
        mode: DictionarySegmentationMode,
        min_parts: usize,
        max_parts: usize,
        min_part_chars: usize,
        boundary_cost: u32,
        min_reading_chars: usize,
        max_values_per_part: usize,
        max_states_per_reading: usize,
        max_edges_per_reading: usize,
        max_expansions_per_reading: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DictionarySegmentationMode {
        None,
        TwoPart,
        Lattice,
    }

    impl DictionarySegmentation {
        const DEFAULT_BOUNDARY_COST: u32 = 1;
        const DEFAULT_MIN_READING_CHARS: usize = 7;
        const DEFAULT_MAX_VALUES_PER_PART: usize = 256;
        const DEFAULT_MAX_STATES_PER_READING: usize = 256;
        const DEFAULT_MAX_EDGES_PER_READING: usize = 4_096;
        const DEFAULT_MAX_EXPANSIONS_PER_READING: usize = 1_024;

        pub const NONE: Self = Self {
            mode: DictionarySegmentationMode::None,
            min_parts: 0,
            max_parts: 0,
            min_part_chars: 0,
            boundary_cost: 0,
            min_reading_chars: 0,
            max_values_per_part: 0,
            max_states_per_reading: 0,
            max_edges_per_reading: 0,
            max_expansions_per_reading: 0,
        };

        pub const TWO_PART: Self = Self {
            mode: DictionarySegmentationMode::TwoPart,
            min_parts: 2,
            max_parts: 2,
            min_part_chars: 2,
            boundary_cost: Self::DEFAULT_BOUNDARY_COST,
            min_reading_chars: Self::DEFAULT_MIN_READING_CHARS,
            max_values_per_part: Self::DEFAULT_MAX_VALUES_PER_PART,
            max_states_per_reading: Self::DEFAULT_MAX_STATES_PER_READING,
            max_edges_per_reading: Self::DEFAULT_MAX_EDGES_PER_READING,
            max_expansions_per_reading: Self::DEFAULT_MAX_EXPANSIONS_PER_READING,
        };

        pub const LATTICE: Self = Self {
            mode: DictionarySegmentationMode::Lattice,
            min_parts: 2,
            max_parts: 4,
            min_part_chars: 1,
            boundary_cost: Self::DEFAULT_BOUNDARY_COST,
            min_reading_chars: Self::DEFAULT_MIN_READING_CHARS,
            max_values_per_part: Self::DEFAULT_MAX_VALUES_PER_PART,
            max_states_per_reading: Self::DEFAULT_MAX_STATES_PER_READING,
            max_edges_per_reading: Self::DEFAULT_MAX_EDGES_PER_READING,
            max_expansions_per_reading: Self::DEFAULT_MAX_EXPANSIONS_PER_READING,
        };

        #[must_use]
        pub const fn boundary_cost(mut self, cost: u32) -> Self {
            self.boundary_cost = cost;
            self
        }

        /// Sets the minimum converted reading length, counted in Unicode scalar
        /// values, before trying segmentation.
        #[must_use]
        pub const fn min_reading_chars(mut self, minimum: usize) -> Self {
            self.min_reading_chars = minimum;
            self
        }

        /// Bounds exact dictionary values retained for each side of a split.
        #[must_use]
        pub const fn max_values_per_part(mut self, limit: usize) -> Self {
            self.max_values_per_part = limit;
            self
        }

        #[must_use]
        pub const fn max_parts(mut self, limit: usize) -> Self {
            self.max_parts = limit;
            self
        }

        #[must_use]
        pub const fn min_part_chars(mut self, minimum: usize) -> Self {
            self.min_part_chars = minimum;
            self
        }

        #[must_use]
        pub const fn max_states_per_reading(mut self, limit: usize) -> Self {
            self.max_states_per_reading = limit;
            self
        }

        #[must_use]
        pub const fn max_edges_per_reading(mut self, limit: usize) -> Self {
            self.max_edges_per_reading = limit;
            self
        }

        /// Bounds joined dictionary values emitted for one converted reading.
        #[must_use]
        pub const fn max_expansions_per_reading(mut self, limit: usize) -> Self {
            self.max_expansions_per_reading = limit;
            self
        }
    }

    impl Default for DictionarySegmentation {
        fn default() -> Self {
            Self::NONE
        }
    }

    enum SegmentationEmission<'a> {
        CompleteStrings,
        Shared(&'a mut dyn FnMut(SharedExpansion) -> bool),
    }

    impl RustMigemo {
        pub fn load(path: impl AsRef<Path>) -> Result<Self, MigemoError> {
            Self::from_bytes(fs::read(path)?)
        }

        pub fn load_with_romaji_table(
            path: impl AsRef<Path>,
            table: RomajiTable,
        ) -> Result<Self, MigemoError> {
            Self::from_bytes_with_romaji_table(fs::read(path)?, table)
        }

        pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, MigemoError> {
            Self::from_bytes_with_romaji_table(bytes, RomajiTable::standard())
        }

        pub fn from_bytes_with_romaji_table(
            bytes: Vec<u8>,
            table: RomajiTable,
        ) -> Result<Self, MigemoError> {
            // rustmigemo currently exposes an infallible constructor containing
            // bounds-checking unwraps. Keep that dependency panic at this adapter.
            let dictionary = catch_unwind(AssertUnwindSafe(|| CompactDictionary::new(&bytes)))
                .map_err(|_| MigemoError::InvalidDictionary)?;
            let safe_keys = catch_unwind(AssertUnwindSafe(|| {
                let mut cursor = Cursor::new(&bytes);
                SafeKeyTrie(CompactDictionary::read_trie(&mut cursor, true))
            }))
            .map_err(|_| MigemoError::InvalidDictionary)?;
            Ok(Self {
                inner: Backend {
                    dictionary,
                    safe_keys,
                    romaji: table,
                    reading_variants: ReadingVariants::default(),
                    dictionary_segmentation: DictionarySegmentation::default(),
                    generation: 1,
                },
            })
        }

        /// Uses a precompiled immutable table for subsequent query expansion.
        #[must_use]
        pub fn with_romaji_table(mut self, table: RomajiTable) -> Self {
            self.inner.romaji = table;
            self.inner.generation = self.inner.generation.wrapping_add(1);
            self
        }

        /// Configures spelling variants independently from the romaji table.
        #[must_use]
        pub const fn with_reading_variants(mut self, variants: ReadingVariants) -> Self {
            self.inner.reading_variants = variants;
            self.inner.generation = self.inner.generation.wrapping_add(1);
            self
        }

        /// Configures bounded dictionary segmentation after romaji conversion.
        #[must_use]
        pub const fn with_dictionary_segmentation(
            mut self,
            segmentation: DictionarySegmentation,
        ) -> Self {
            self.inner.dictionary_segmentation = segmentation;
            self.inner.generation = self.inner.generation.wrapping_add(1);
            self
        }
    }

    impl RustMigemo {
        fn expand_internal(
            &self,
            term: &str,
            emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
            segmentation_emission: &mut SegmentationEmission<'_>,
            include_mixed_input: bool,
            share_omitted_long_vowels: bool,
        ) -> Result<(), ExpansionError> {
            let lower = lowercase_nfc(term);
            let lower = lower.as_ref();
            let Backend {
                dictionary,
                safe_keys,
                romaji,
                reading_variants,
                dictionary_segmentation,
                ..
            } = &self.inner;
            let reading_variants = if share_omitted_long_vowels {
                reading_variants.omitted_long_vowels(false)
            } else {
                *reading_variants
            };
            if include_mixed_input && !visit_mixed_roman_kana(romaji, lower, emit)? {
                return Ok(());
            }
            let mut romaji_scratch = RomajiScratch::default();
            let mut dictionary_key = Vec::<u16>::with_capacity(lower.len());
            let mut dictionary_word = String::new();
            let mut katakana = String::with_capacity(lower.len());
            let mut spelling = String::with_capacity(lower.len());
            let spelling_bound = spelling_variant_bound(lower, reading_variants).max(1);
            let kana_mora_budget = MAX_KANA_MORA_VARIANTS.min(
                reading_variants
                    .max_generated_spellings
                    .saturating_sub(spelling_bound),
            );
            let mut kana_mora_scratch = KanaMoraScratch::new(lower.len(), kana_mora_budget);

            let exact_flow = {
                let mut process_reading = |reading: &str,
                                           spelling: &str,
                                           cost: u32,
                                           reason: Option<TransformationReason>|
                 -> Result<bool, ExpansionError> {
                    if reading != spelling
                        && !emit(apply_reading_reason(
                            Expansion::borrowed(reading, InterpretationKind::Kana),
                            cost,
                            reason,
                        ))
                    {
                        return Ok(false);
                    }
                    if hira_to_kata_into(reading, &mut katakana)
                        && !emit(apply_reading_reason(
                            Expansion::borrowed(&katakana, InterpretationKind::Kana),
                            cost,
                            reason,
                        ))
                    {
                        return Ok(false);
                    }
                    dictionary_key.clear();
                    dictionary_key.extend(reading.encode_utf16());
                    if !dictionary_search(dictionary, safe_keys, &dictionary_key, &mut |encoded| {
                        utf16_to_string_into(&encoded, &mut dictionary_word);
                        emit(apply_reading_reason(
                            Expansion::borrowed(
                                &dictionary_word,
                                InterpretationKind::DictionaryExact,
                            ),
                            cost,
                            reason,
                        ))
                    })? {
                        return Ok(false);
                    }
                    emit_dictionary_segmentations(
                        dictionary,
                        safe_keys,
                        reading,
                        InterpretationKind::DictionaryExact,
                        *dictionary_segmentation,
                        cost,
                        reason,
                        segmentation_emission,
                        emit,
                    )
                };

                reading_variants.visit_spellings(
                    lower,
                    &mut spelling,
                    &mut |spelling, cost, spelling_variant| {
                        romaji.visit_exact(spelling, &mut romaji_scratch, &mut |reading| {
                            let reason =
                                spelling_variant.then_some(TransformationReason::LongVowel);
                            if !process_reading(reading, spelling, cost, reason)? {
                                return Ok(false);
                            }
                            let mut mora_error = None;
                            let continued = visit_kana_mora_variants(
                                reading,
                                cost,
                                reading_variants,
                                spelling_variant,
                                &mut kana_mora_scratch,
                                &mut |mora_reading, mora_cost, mora_reason| match process_reading(
                                    mora_reading,
                                    spelling,
                                    mora_cost,
                                    Some(mora_reason),
                                ) {
                                    Ok(continued) => continued,
                                    Err(error) => {
                                        mora_error = Some(error);
                                        false
                                    }
                                },
                            );
                            if let Some(error) = mora_error {
                                return Err(error);
                            }
                            Ok(continued)
                        })
                    },
                )?
            };
            match exact_flow {
                SpellingFlow::Continue => {}
                SpellingFlow::VisitorStopped => return Ok(()),
                SpellingFlow::LimitReached => {
                    return Err(spelling_limit_error(reading_variants));
                }
            }

            let predictive_flow = reading_variants.visit_spellings(
                lower,
                &mut spelling,
                &mut |spelling, cost, variant| {
                    romaji.visit_predictive(
                        spelling,
                        &mut romaji_scratch,
                        &mut |reading, prediction| {
                            if prediction == PredictionKind::Exact {
                                return Ok(true);
                            }
                            if reading != spelling
                                && !emit(apply_reading_variant(
                                    Expansion::borrowed(
                                        reading,
                                        InterpretationKind::DictionaryPrefix,
                                    ),
                                    cost,
                                    variant,
                                ))
                            {
                                return Ok(false);
                            }
                            if hira_to_kata_into(reading, &mut katakana)
                                && !emit(apply_reading_variant(
                                    Expansion::borrowed(
                                        &katakana,
                                        InterpretationKind::DictionaryPrefix,
                                    ),
                                    cost,
                                    variant,
                                ))
                            {
                                return Ok(false);
                            }
                            dictionary_key.clear();
                            dictionary_key.extend(reading.encode_utf16());
                            if !dictionary_predictive_search(
                                dictionary,
                                safe_keys,
                                &dictionary_key,
                                &mut |encoded| {
                                    utf16_to_string_into(&encoded, &mut dictionary_word);
                                    emit(apply_reading_variant(
                                        Expansion::borrowed(
                                            &dictionary_word,
                                            InterpretationKind::DictionaryPrefix,
                                        ),
                                        cost,
                                        variant,
                                    ))
                                },
                            )? {
                                return Ok(false);
                            }
                            emit_dictionary_segmentations(
                                dictionary,
                                safe_keys,
                                reading,
                                InterpretationKind::DictionaryPrefix,
                                *dictionary_segmentation,
                                cost,
                                variant.then_some(TransformationReason::LongVowel),
                                segmentation_emission,
                                emit,
                            )
                        },
                    )
                },
            )?;
            match predictive_flow {
                SpellingFlow::Continue => {}
                SpellingFlow::VisitorStopped => return Ok(()),
                SpellingFlow::LimitReached => {
                    return Err(spelling_limit_error(reading_variants));
                }
            }
            visit_ascii_prefixed_kana(romaji, lower, emit)?;
            Ok(())
        }
    }

    impl JapaneseExpander for RustMigemo {
        fn expand(
            &self,
            term: &str,
            emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        ) -> Result<(), ExpansionError> {
            self.expand_internal(
                term,
                emit,
                &mut SegmentationEmission::CompleteStrings,
                true,
                false,
            )
        }

        fn expand_for_query(
            &self,
            term: &str,
            emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
            emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
        ) -> Result<(), ExpansionError> {
            let lower = lowercase_nfc(term);
            let share_omitted_long_vowels = should_share_omitted_long_vowel_spellings(
                lower.as_ref(),
                self.inner.reading_variants,
            );
            if share_omitted_long_vowels
                && let Some(graph) =
                    shared_omitted_long_vowel_spellings(lower.as_ref(), self.inner.reading_variants)
                && !emit_shared(graph)
            {
                return Ok(());
            }
            self.expand_internal(
                term,
                emit,
                &mut SegmentationEmission::Shared(emit_shared),
                true,
                share_omitted_long_vowels,
            )
        }

        fn shared_expansions_for_query(
            &self,
            term: &str,
            emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
        ) -> Result<(), ExpansionError> {
            let lower = lowercase_nfc(term);
            let share_omitted_long_vowels = should_share_omitted_long_vowel_spellings(
                lower.as_ref(),
                self.inner.reading_variants,
            );
            if share_omitted_long_vowels
                && let Some(graph) =
                    shared_omitted_long_vowel_spellings(lower.as_ref(), self.inner.reading_variants)
                && !emit_shared(graph)
            {
                return Ok(());
            }
            self.expand_internal(
                term,
                &mut |_| true,
                &mut SegmentationEmission::Shared(emit_shared),
                false,
                share_omitted_long_vowels,
            )
        }

        fn shared_mixed_kana_segments<'a>(&'a self, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
            mixed_kana_segments(&self.inner.romaji, term)
        }

        fn generation(&self) -> u64 {
            self.inner.generation
        }
    }

    fn hira_to_kata_into(value: &str, output: &mut String) -> bool {
        output.clear();
        output.extend(value.chars().map(|ch| match ch {
            '\u{3041}'..='\u{3096}' => {
                char::from_u32(ch as u32 + 0x60).expect("valid katakana scalar")
            }
            _ => ch,
        }));
        output != value
    }

    fn lowercase_nfc(value: &str) -> Cow<'_, str> {
        if is_nfc(value) && value.chars().all(is_lowercase_identity) {
            Cow::Borrowed(value)
        } else {
            Cow::Owned(value.chars().flat_map(char::to_lowercase).nfc().collect())
        }
    }

    fn is_lowercase_identity(ch: char) -> bool {
        let mut lowercase = ch.to_lowercase();
        lowercase.next() == Some(ch) && lowercase.next().is_none()
    }

    fn utf16_to_string_into(value: &[u16], output: &mut String) {
        output.clear();
        output.extend(
            char::decode_utf16(value.iter().copied())
                .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER)),
        );
    }

    fn dictionary_search(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        key: &Vec<u16>,
        visit: &mut impl FnMut(Vec<u16>) -> bool,
    ) -> Result<bool, ExpansionError> {
        if !safe_keys.contains(key) {
            return Ok(true);
        }
        dictionary_values(|| dictionary.search(key), visit)
    }

    fn dictionary_predictive_search(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        key: &[u16],
        visit: &mut impl FnMut(Vec<u16>) -> bool,
    ) -> Result<bool, ExpansionError> {
        // A completed input prefix may point at a leaf entry itself (for
        // example `kensak` predicts `けんさく`); the upstream predictive
        // iterator includes that node before visiting descendants.
        if !safe_keys.contains(key) {
            return Ok(true);
        }
        dictionary_values(|| dictionary.predictive_search(key), visit)
    }

    fn dictionary_values<I>(
        values: impl FnOnce() -> I,
        visit: &mut impl FnMut(Vec<u16>) -> bool,
    ) -> Result<bool, ExpansionError>
    where
        I: Iterator<Item = Vec<u16>>,
    {
        let mut completed = true;
        match catch_unwind(AssertUnwindSafe(|| {
            for value in values() {
                if !visit(value) {
                    completed = false;
                    break;
                }
            }
        })) {
            Ok(()) => Ok(completed),
            Err(payload) if is_missing_edge_panic(&*payload) => Ok(true),
            Err(_) => Err(ExpansionError::new("rustmigemo dictionary lookup panicked")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_dictionary_segmentations(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        reading: &str,
        kind: InterpretationKind,
        segmentation: DictionarySegmentation,
        base_cost: u32,
        reason: Option<TransformationReason>,
        emission: &mut SegmentationEmission<'_>,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<bool, ExpansionError> {
        match segmentation.mode {
            DictionarySegmentationMode::None => Ok(true),
            DictionarySegmentationMode::TwoPart => emit_two_part_dictionary_expansions(
                dictionary,
                safe_keys,
                reading,
                kind,
                segmentation,
                &mut |expansion| emit(apply_reading_reason(expansion, base_cost, reason)),
            ),
            DictionarySegmentationMode::Lattice => {
                let Some(graph) = build_dictionary_segmentation_lattice(
                    dictionary,
                    safe_keys,
                    reading,
                    kind,
                    segmentation,
                    base_cost,
                    reason,
                )?
                else {
                    return Ok(true);
                };
                match emission {
                    SegmentationEmission::CompleteStrings => enumerate_shared_expansion(
                        &graph,
                        segmentation.max_expansions_per_reading,
                        emit,
                    ),
                    SegmentationEmission::Shared(emit_shared) => Ok((**emit_shared)(graph)),
                }
            }
        }
    }

    fn emit_two_part_dictionary_expansions(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        reading: &str,
        kind: InterpretationKind,
        segmentation: DictionarySegmentation,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<bool, ExpansionError> {
        if segmentation.mode != DictionarySegmentationMode::TwoPart {
            return Ok(true);
        }

        let boundaries = reading
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(reading.len()))
            .collect::<Vec<_>>();
        let char_count = boundaries.len().saturating_sub(1);
        if char_count < 4 || char_count < segmentation.min_reading_chars {
            return Ok(true);
        }

        let mut left_key = Vec::<u16>::new();
        let mut right_key = Vec::<u16>::new();
        let mut left_values = Vec::<String>::new();
        let mut right_values = Vec::<String>::new();
        let mut joined = String::new();
        let mut emitted = 0usize;

        for &split in boundaries[2..=char_count - 2].iter().rev() {
            left_key.clear();
            left_key.extend(reading[..split].encode_utf16());
            right_key.clear();
            right_key.extend(reading[split..].encode_utf16());

            collect_dictionary_values(
                dictionary,
                safe_keys,
                &left_key,
                segmentation.max_values_per_part,
                "two-part dictionary segmentation",
                &mut left_values,
            )?;
            if left_values.is_empty() {
                continue;
            }
            collect_dictionary_values(
                dictionary,
                safe_keys,
                &right_key,
                segmentation.max_values_per_part,
                "two-part dictionary segmentation",
                &mut right_values,
            )?;

            for left in &left_values {
                for right in &right_values {
                    if emitted >= segmentation.max_expansions_per_reading {
                        return Err(ExpansionError::new(format!(
                            "two-part dictionary segmentation exceeded its limit of {} expansions for one reading",
                            segmentation.max_expansions_per_reading
                        )));
                    }
                    joined.clear();
                    joined.reserve(left.len().saturating_add(right.len()));
                    joined.push_str(left);
                    joined.push_str(right);
                    emitted += 1;
                    if !emit(
                        Expansion::borrowed(&joined, kind)
                            .additional_cost(segmentation.boundary_cost),
                    ) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_dictionary_segmentation_lattice(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        reading: &str,
        kind: InterpretationKind,
        segmentation: DictionarySegmentation,
        base_cost: u32,
        reason: Option<TransformationReason>,
    ) -> Result<Option<SharedExpansion>, ExpansionError> {
        const LABEL: &str = "dictionary segmentation lattice";
        if segmentation.min_parts < 2
            || segmentation.max_parts < segmentation.min_parts
            || segmentation.min_part_chars == 0
        {
            return Err(ExpansionError::new(
                "dictionary segmentation lattice has invalid part-count or part-length bounds",
            ));
        }

        let boundaries = reading
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(reading.len()))
            .collect::<Vec<_>>();
        let char_count = boundaries.len().saturating_sub(1);
        let minimum_chars = segmentation
            .min_part_chars
            .saturating_mul(segmentation.min_parts);
        if char_count < minimum_chars || char_count < segmentation.min_reading_chars {
            return Ok(None);
        }
        if segmentation.max_states_per_reading == 0 {
            return Err(ExpansionError::new(
                "dictionary segmentation lattice exceeded its limit of 0 states for one reading",
            ));
        }

        let mut state_keys = vec![(0usize, 0usize)];
        let mut state_by_key = BTreeMap::from([((0usize, 0usize), 0usize)]);
        let mut states = vec![SharedExpansionState {
            edges: Vec::new(),
            accepting: None,
        }];
        let mut pending = VecDeque::from([0usize]);
        let mut key = Vec::<u16>::new();
        let mut values = Vec::<String>::new();
        let mut edge_count = 0usize;

        while let Some(state_index) = pending.pop_front() {
            let (position, parts) = state_keys[state_index];
            if position == char_count || parts >= segmentation.max_parts {
                continue;
            }

            let mut trie_node = 1usize;
            key.clear();
            'end_positions: for end in position + 1..=char_count {
                let scalar = &reading[boundaries[end - 1]..boundaries[end]];
                for unit in scalar.encode_utf16() {
                    let Some(next) = safe_keys.child(trie_node, unit) else {
                        break 'end_positions;
                    };
                    trie_node = next;
                    key.push(unit);
                }
                if end - position < segmentation.min_part_chars {
                    continue;
                }
                let next_parts = parts + 1;
                if !segmented_target_is_viable(end, next_parts, char_count, segmentation) {
                    continue;
                }

                collect_dictionary_values(
                    dictionary,
                    safe_keys,
                    &key,
                    segmentation.max_values_per_part,
                    LABEL,
                    &mut values,
                )?;
                values.retain(|value| !value.is_empty());
                values.sort();
                values.dedup();
                if values.is_empty() {
                    continue;
                }

                let target_key = (end, next_parts);
                let target = if let Some(&known) = state_by_key.get(&target_key) {
                    known
                } else {
                    if states.len() >= segmentation.max_states_per_reading {
                        return Err(ExpansionError::new(format!(
                            "{LABEL} exceeded its limit of {} states for one reading",
                            segmentation.max_states_per_reading
                        )));
                    }
                    let accepting = (end == char_count).then(|| SharedExpansionAcceptance {
                        kind,
                        cost: base_cost.saturating_add(
                            segmentation
                                .boundary_cost
                                .saturating_mul(u32::try_from(next_parts - 1).unwrap_or(u32::MAX)),
                        ),
                        reason,
                    });
                    let next = states.len();
                    states.push(SharedExpansionState {
                        edges: Vec::new(),
                        accepting,
                    });
                    state_keys.push(target_key);
                    state_by_key.insert(target_key, next);
                    if end < char_count {
                        pending.push_back(next);
                    }
                    next
                };

                if edge_count.saturating_add(values.len()) > segmentation.max_edges_per_reading {
                    return Err(ExpansionError::new(format!(
                        "{LABEL} exceeded its limit of {} edges for one reading",
                        segmentation.max_edges_per_reading
                    )));
                }
                states[state_index].edges.extend(
                    values
                        .iter()
                        .cloned()
                        .map(|text| SharedExpansionEdge { text, to: target }),
                );
                edge_count += values.len();
            }
        }

        let mut live = states
            .iter()
            .map(|state| state.accepting.is_some())
            .collect::<Vec<_>>();
        loop {
            let mut changed = false;
            for index in (0..states.len()).rev() {
                if !live[index] && states[index].edges.iter().any(|edge| live[edge.to]) {
                    live[index] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if !live[0] {
            return Ok(None);
        }

        let mut remap = vec![usize::MAX; states.len()];
        let mut retained = Vec::with_capacity(live.iter().filter(|&&value| value).count());
        for (old, state) in states.into_iter().enumerate() {
            if live[old] {
                remap[old] = retained.len();
                retained.push(state);
            }
        }
        for state in &mut retained {
            state.edges.retain(|edge| live[edge.to]);
            for edge in &mut state.edges {
                edge.to = remap[edge.to];
            }
            state.edges.sort_unstable_by(|left, right| {
                left.text.cmp(&right.text).then(left.to.cmp(&right.to))
            });
            state
                .edges
                .dedup_by(|left, right| left.text == right.text && left.to == right.to);
        }
        Ok(Some(SharedExpansion { states: retained }))
    }

    fn segmented_target_is_viable(
        end: usize,
        parts: usize,
        char_count: usize,
        segmentation: DictionarySegmentation,
    ) -> bool {
        if end == char_count {
            return parts >= segmentation.min_parts && parts <= segmentation.max_parts;
        }
        if parts >= segmentation.max_parts {
            return false;
        }
        let additional_parts = segmentation.min_parts.saturating_sub(parts).max(1);
        char_count.saturating_sub(end)
            >= additional_parts.saturating_mul(segmentation.min_part_chars)
    }

    fn enumerate_shared_expansion(
        graph: &SharedExpansion,
        limit: usize,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<bool, ExpansionError> {
        fn visit(
            graph: &SharedExpansion,
            state: usize,
            path: &mut String,
            emitted: &mut usize,
            limit: usize,
            emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        ) -> Result<bool, ExpansionError> {
            if let Some(accepting) = graph.states[state].accepting {
                if *emitted >= limit {
                    return Err(ExpansionError::new(format!(
                        "dictionary segmentation lattice exceeded its limit of {limit} expansions for one reading"
                    )));
                }
                *emitted += 1;
                let expansion =
                    Expansion::borrowed(path, accepting.kind).additional_cost(accepting.cost);
                let expansion = if let Some(reason) = accepting.reason {
                    expansion.reason(reason)
                } else {
                    expansion
                };
                if !emit(expansion) {
                    return Ok(false);
                }
            }
            for edge in &graph.states[state].edges {
                let previous_len = path.len();
                path.push_str(&edge.text);
                let continued = visit(graph, edge.to, path, emitted, limit, emit)?;
                path.truncate(previous_len);
                if !continued {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        visit(graph, 0, &mut String::new(), &mut 0usize, limit, emit)
    }

    fn collect_dictionary_values(
        dictionary: &CompactDictionary,
        safe_keys: &SafeKeyTrie,
        key: &Vec<u16>,
        limit: usize,
        label: &str,
        output: &mut Vec<String>,
    ) -> Result<(), ExpansionError> {
        output.clear();
        let mut exceeded = false;
        dictionary_search(dictionary, safe_keys, key, &mut |encoded| {
            if output.len() >= limit {
                exceeded = true;
                return false;
            }
            output.push(String::from_utf16_lossy(&encoded));
            true
        })?;
        if exceeded {
            return Err(ExpansionError::new(format!(
                "{label} exceeded its limit of {limit} values for one part"
            )));
        }
        Ok(())
    }

    fn is_missing_edge_panic(payload: &(dyn std::any::Any + Send)) -> bool {
        payload
            .downcast_ref::<&str>()
            .is_some_and(|message| message.contains("get() access out of bounds"))
            || payload
                .downcast_ref::<String>()
                .is_some_and(|message| message.contains("get() access out of bounds"))
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashMap;

        use rustmigemo::migemo::compact_dictionary_builder;

        use super::*;

        fn fixture_dictionary() -> Vec<u8> {
            let entries = include_str!("../../../fixtures/dictionary/basic.tsv")
                .lines()
                .map(|line| {
                    let mut columns = line.split('\t');
                    let reading = columns.next().expect("fixture reading").to_owned();
                    let candidates = columns.map(str::to_owned).collect::<Vec<_>>();
                    assert!(
                        !candidates.is_empty(),
                        "fixture entry must have a candidate"
                    );
                    (reading, candidates)
                })
                .collect::<HashMap<_, _>>();
            compact_dictionary_builder::build(entries)
        }

        #[test]
        fn dictionary_mode_keeps_a_mixed_ime_kana_route_independent_of_word_expansion() {
            let adapter = RustMigemo::from_bytes(fixture_dictionary()).expect("fixture dictionary");
            let mut paths = Vec::new();
            adapter
                .expand("konkai𪚥shiti", &mut |value| {
                    paths.push((value.text().to_owned(), value.kind()));
                    true
                })
                .expect("mixed dictionary-mode input");
            assert!(paths.contains(&("こんかい𪚥しち".to_owned(), InterpretationKind::Kana)));
            assert!(!paths.iter().any(|(path, _)| path.contains('𪚢')));
        }

        fn two_part_dictionary(left: Vec<&str>, right: Vec<&str>) -> Vec<u8> {
            compact_dictionary_builder::build(HashMap::from([
                (
                    "しょうかき".to_owned(),
                    left.into_iter().map(str::to_owned).collect(),
                ),
                (
                    "ないか".to_owned(),
                    right.into_iter().map(str::to_owned).collect(),
                ),
            ]))
        }

        fn three_part_dictionary() -> Vec<u8> {
            compact_dictionary_builder::build(HashMap::from([
                ("とうきょう".to_owned(), vec!["東京".to_owned()]),
                ("と".to_owned(), vec!["都".to_owned()]),
                ("ちょう".to_owned(), vec!["庁".to_owned()]),
            ]))
        }

        #[test]
        fn safe_key_guard_rejects_missing_leaf_and_preserves_prefixes() {
            let adapter = RustMigemo::from_bytes(two_part_dictionary(vec!["消化器"], vec!["内科"]))
                .expect("fixture dictionary");
            let keys = &adapter.inner.safe_keys;
            assert!(keys.contains(&"しょうかき".encode_utf16().collect::<Vec<_>>()));
            assert!(keys.contains(&"しょう".encode_utf16().collect::<Vec<_>>()));
            assert!(!keys.contains(&"しょうかきx".encode_utf16().collect::<Vec<_>>()));
            assert!(keys.contains(&"ないか".encode_utf16().collect::<Vec<_>>()));

            let mut visited = false;
            dictionary_search(
                &adapter.inner.dictionary,
                keys,
                &"ないかx".encode_utf16().collect(),
                &mut |_| {
                    visited = true;
                    true
                },
            )
            .expect("unknown key is skipped without upstream traversal");
            assert!(!visited);
        }

        #[test]
        fn adapter_distinguishes_exact_and_prefix_dictionary_paths() {
            let adapter = RustMigemo::from_bytes(fixture_dictionary()).expect("fixture dictionary");

            let mut exact = Vec::new();
            adapter
                .expand("kensaku", &mut |value| {
                    exact.push((value.text().to_owned(), value.kind()));
                    true
                })
                .expect("expand");
            assert!(exact.contains(&("検索".to_owned(), InterpretationKind::DictionaryExact)));
            assert!(!exact.contains(&("検索".to_owned(), InterpretationKind::DictionaryPrefix)));

            let mut prefix = Vec::new();
            adapter
                .expand("kensak", &mut |value| {
                    prefix.push((value.text().to_owned(), value.kind()));
                    true
                })
                .expect("expand");
            assert!(prefix.contains(&("検索".to_owned(), InterpretationKind::DictionaryPrefix)));
        }

        #[test]
        fn adapter_stops_dictionary_iteration_when_the_budget_callback_stops() {
            let bytes = compact_dictionary_builder::build(HashMap::from([(
                "けんさ".to_owned(),
                vec!["検査".to_owned(), "検索".to_owned(), "研鑽".to_owned()],
            )]));
            let adapter = RustMigemo::from_bytes(bytes).expect("fixture dictionary");

            let mut emitted = 0;
            adapter
                .expand("けんさ", &mut |_| {
                    emitted += 1;
                    false
                })
                .expect("expand");
            assert_eq!(emitted, 1);
        }

        #[test]
        fn romanized_long_vowels_reach_the_dictionary() {
            let adapter = RustMigemo::from_bytes(fixture_dictionary()).expect("fixture dictionary");
            for (roman, expected) in [
                ("tokyo", "東京"),
                ("tōkyō", "東京"),
                ("TÔKYÔ", "東京"),
                ("to\u{304}kyo\u{304}", "東京"),
                ("basan", "婆さん"),
                ("nisan", "兄さん"),
                ("kuki", "空気"),
                ("sense", "先生"),
                ("nesan", "姉さん"),
                ("oba", "大場"),
            ] {
                let mut expansions = Vec::new();
                adapter
                    .expand(roman, &mut |expansion| {
                        expansions.push((expansion.text().to_owned(), expansion.kind()));
                        true
                    })
                    .expect("expand");
                assert!(
                    expansions
                        .contains(&(expected.to_owned(), InterpretationKind::DictionaryExact)),
                    "{roman} did not expand to {expected}: {expansions:?}"
                );
            }
        }

        #[test]
        fn omitted_long_vowel_costs_more_than_a_written_ime_spelling() {
            let bytes = compact_dictionary_builder::build(HashMap::from([(
                "しょうかき".to_owned(),
                vec!["消化器".to_owned()],
            )]));
            let adapter = RustMigemo::from_bytes(bytes).expect("fixture dictionary");
            for (query, expected_cost, expected_reason) in [
                ("syokaki", 5, Some(TransformationReason::LongVowel)),
                ("syoukaki", 0, None),
            ] {
                let mut outcomes = Vec::new();
                adapter
                    .expand(query, &mut |expansion| {
                        if expansion.text() == "消化器"
                            && expansion.kind() == InterpretationKind::DictionaryExact
                        {
                            outcomes.push((expansion.cost(), expansion.transformation_reason()));
                        }
                        true
                    })
                    .expect("dictionary expansion");
                assert!(
                    outcomes.contains(&(expected_cost, expected_reason)),
                    "query {query}: {outcomes:?}"
                );
                assert!(
                    outcomes.iter().all(|(cost, _)| *cost >= expected_cost),
                    "query {query}: {outcomes:?}"
                );
            }
        }

        #[test]
        fn an_unwritten_long_vowel_does_not_erase_a_katakana_long_mark() {
            let bytes = compact_dictionary_builder::build(HashMap::from([
                ("びる".to_owned(), vec!["ビル".to_owned()]),
                ("びーる".to_owned(), vec!["ビール".to_owned()]),
            ]));
            let adapter = RustMigemo::from_bytes(bytes).expect("fixture dictionary");
            let mut exact_words = Vec::new();
            adapter
                .expand("biru", &mut |expansion| {
                    if expansion.kind() == InterpretationKind::DictionaryExact {
                        exact_words.push((
                            expansion.text().to_owned(),
                            expansion.cost(),
                            expansion.transformation_reason(),
                        ));
                    }
                    true
                })
                .expect("short-vowel expansion");
            assert!(exact_words.iter().any(|word| word.0 == "ビル"));
            assert!(
                exact_words.iter().all(|word| word.0 != "ビール"),
                "{exact_words:?}"
            );
        }

        #[test]
        fn kana_mora_variants_reach_dictionary_entries_with_weighted_reasons() {
            let bytes = compact_dictionary_builder::build(HashMap::from([
                ("がこう".to_owned(), vec!["我行".to_owned()]),
                ("がっこう".to_owned(), vec!["学校".to_owned()]),
                ("しよう".to_owned(), vec!["使用".to_owned()]),
                ("しょう".to_owned(), vec!["賞".to_owned()]),
            ]));
            let adapter = RustMigemo::from_bytes(bytes.clone()).expect("fixture dictionary");
            for (query, exact, corrected, reason) in [
                ("gakou", "我行", "学校", TransformationReason::Sokuon),
                ("shiyou", "使用", "賞", TransformationReason::SmallKana),
            ] {
                let mut words = Vec::new();
                adapter
                    .expand(query, &mut |expansion| {
                        if expansion.kind() == InterpretationKind::DictionaryExact {
                            words.push((
                                expansion.text().to_owned(),
                                expansion.cost(),
                                expansion.transformation_reason(),
                            ));
                        }
                        true
                    })
                    .expect("mora dictionary expansion");
                assert!(
                    words.contains(&(exact.to_owned(), 0, None)),
                    "{query}: {words:?}"
                );
                assert!(
                    words.contains(&(corrected.to_owned(), 4, Some(reason))),
                    "{query}: {words:?}"
                );
            }

            let strict = RustMigemo::from_bytes(bytes)
                .expect("strict dictionary")
                .with_reading_variants(ReadingVariants::NONE);
            let mut strict_words = Vec::new();
            strict
                .expand("gakou", &mut |expansion| {
                    if expansion.kind() == InterpretationKind::DictionaryExact {
                        strict_words.push(expansion.text().to_owned());
                    }
                    true
                })
                .expect("strict expansion");
            assert_eq!(strict_words, ["我行"]);
        }

        #[test]
        fn custom_romaji_rules_drive_exact_and_partial_dictionary_lookup() {
            let bytes = compact_dictionary_builder::build(HashMap::from([
                ("すぃ".to_owned(), vec!["推移".to_owned()]),
                ("かすたむ".to_owned(), vec!["カスタム".to_owned()]),
            ]));
            let table = crate::romaji::RomajiTableBuilder::standard()
                .replace("si", ["すぃ"])
                .add("qzx", ["かすたむ"])
                .build()
                .expect("custom table");
            let adapter =
                RustMigemo::from_bytes_with_romaji_table(bytes, table).expect("fixture dictionary");

            let mut exact = Vec::new();
            adapter
                .expand("SI", &mut |expansion| {
                    exact.push((expansion.text().to_owned(), expansion.kind()));
                    true
                })
                .expect("exact expansion");
            assert!(exact.contains(&("推移".to_owned(), InterpretationKind::DictionaryExact)));

            let mut partial = Vec::new();
            adapter
                .expand("qz", &mut |expansion| {
                    partial.push((expansion.text().to_owned(), expansion.kind()));
                    true
                })
                .expect("partial expansion");
            assert!(
                partial.contains(&("カスタム".to_owned(), InterpretationKind::DictionaryPrefix))
            );
        }

        #[test]
        fn long_vowel_variants_can_be_disabled_independently_of_the_table() {
            let bytes = compact_dictionary_builder::build(HashMap::from([(
                "とうきょう".to_owned(),
                vec!["東京".to_owned()],
            )]));
            let adapter = RustMigemo::from_bytes(bytes)
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE);
            let mut expansions = Vec::new();
            adapter
                .expand("tokyo", &mut |expansion| {
                    expansions.push(expansion.text().to_owned());
                    true
                })
                .expect("expand");
            assert!(!expansions.iter().any(|value| value == "東京"));
        }

        #[test]
        fn long_vowel_spelling_generation_has_its_own_bound() {
            let variants = ReadingVariants::COMMON.max_generated_spellings(32);
            let mut buffer = String::new();
            let mut generated = Vec::new();

            let flow = variants
                .visit_spellings("ototototototo", &mut buffer, &mut |spelling, _, _| {
                    generated.push(spelling.to_owned());
                    Ok::<_, ()>(true)
                })
                .expect("infallible visitor");

            assert_eq!(flow, SpellingFlow::LimitReached);
            assert_eq!(generated.len(), 33, "original plus bounded variants");
            assert_eq!(generated[0], "ototototototo");
            assert!(
                generated
                    .iter()
                    .any(|spelling| spelling == "outoutoutoutoutouto")
            );
        }

        #[test]
        fn query_compiler_shares_long_vowel_spellings_past_the_enumeration_limit() {
            let bytes = compact_dictionary_builder::build(HashMap::from([(
                "わ".to_owned(),
                vec!["和".to_owned()],
            )]));
            let adapter = RustMigemo::from_bytes(bytes)
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::COMMON.max_generated_spellings(1));
            let program = crate::query::QueryCompiler::new(adapter)
                .compile("oto")
                .expect("query compilation must retain spelling choices as a graph");
            assert!(!program.terms().is_empty());
        }

        #[test]
        fn written_long_vowels_keep_place_name_query_within_the_default_budget() {
            let adapter = RustMigemo::from_bytes(fixture_dictionary())
                .expect("fixture dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
            let program = crate::query::QueryCompiler::new(adapter)
                .compile("toukyoutochou")
                .expect("ordinary written long vowels must compile");
            assert!(!program.terms().is_empty());
        }

        #[test]
        fn lattice_segmentation_reaches_three_ordered_parts_with_a_short_middle_key() {
            let adapter = RustMigemo::from_bytes(three_part_dictionary())
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(DictionarySegmentation::LATTICE.boundary_cost(3));
            let mut expansions = Vec::new();

            adapter
                .expand("toukyoutochou", &mut |expansion| {
                    expansions.push((
                        expansion.text().to_owned(),
                        expansion.kind(),
                        expansion.cost(),
                    ));
                    true
                })
                .expect("three-part expansion");

            assert!(expansions.contains(&(
                "東京都庁".to_owned(),
                InterpretationKind::DictionaryExact,
                6,
            )));
            assert!(!expansions.iter().any(|(text, _, _)| text == "庁都東京"));
        }

        #[test]
        fn query_compiler_keeps_dense_segment_products_as_a_shared_graph() {
            const VALUES: &[&str] = &["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛"];
            let dictionary = (1..=4)
                .map(|length| {
                    (
                        "あ".repeat(length),
                        VALUES.iter().map(|value| (*value).to_owned()).collect(),
                    )
                })
                .collect::<HashMap<_, Vec<String>>>();
            let bytes = compact_dictionary_builder::build(dictionary);
            let segmentation = DictionarySegmentation::LATTICE.min_reading_chars(1);

            let direct = RustMigemo::from_bytes(bytes.clone())
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(segmentation);
            let error = direct
                .expand("aaaaaaaa", &mut |_| true)
                .expect_err("complete-string compatibility API remains explicitly bounded");
            assert!(error.to_string().contains("limit of 1024 expansions"));

            fn complete_paths(position: usize, parts: usize) -> usize {
                if position == 8 {
                    return usize::from((2..=4).contains(&parts));
                }
                if parts == 4 {
                    return 0;
                }
                (1..=4)
                    .filter(|length| position + length <= 8)
                    .map(|length| 8 * complete_paths(position + length, parts + 1))
                    .sum()
            }
            let completed_products = complete_paths(0, 0);
            assert!(completed_products > 100_000);

            let shared = RustMigemo::from_bytes(bytes)
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(segmentation);
            let program = crate::query::QueryCompiler::new(shared)
                .compile("aaaaaaaa")
                .expect("shared lattice does not consume the complete-string output budget");
            assert!(program.state_count() < completed_products);
            assert!(program.edge_count() < completed_products);
            assert!(program.state_count() < 512, "{}", program.state_count());
            assert!(program.edge_count() < 4_096, "{}", program.edge_count());
        }

        #[test]
        fn lattice_segmentation_reports_its_edge_budget() {
            let adapter = RustMigemo::from_bytes(three_part_dictionary())
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(
                    DictionarySegmentation::LATTICE.max_edges_per_reading(1),
                );

            let error = adapter
                .expand("toukyoutochou", &mut |_| true)
                .expect_err("lattice edge truncation must be explicit");
            assert!(
                error
                    .to_string()
                    .contains("limit of 1 edges for one reading")
            );
        }

        #[test]
        fn two_part_segmentation_reaches_an_ordered_compound_without_a_whole_entry() {
            let adapter =
                RustMigemo::from_bytes(two_part_dictionary(vec!["消化器", "消火器"], vec!["内科"]))
                    .expect("fixture dictionary")
                    .with_dictionary_segmentation(
                        DictionarySegmentation::TWO_PART.boundary_cost(7),
                    );
            let mut expansions = Vec::new();

            adapter
                .expand("syokakinaika", &mut |expansion| {
                    expansions.push((
                        expansion.text().to_owned(),
                        expansion.kind(),
                        expansion.cost(),
                    ));
                    true
                })
                .expect("expand");

            assert!(expansions.contains(&(
                "消化器内科".to_owned(),
                InterpretationKind::DictionaryExact,
                12,
            )));
            assert!(!expansions.iter().any(|(text, _, _)| text == "内科消化器"));
        }

        #[test]
        fn two_part_segmentation_is_disabled_by_default() {
            let adapter = RustMigemo::from_bytes(two_part_dictionary(vec!["消化器"], vec!["内科"]))
                .expect("fixture dictionary");
            let mut expansions = Vec::new();

            adapter
                .expand("syokakinaika", &mut |expansion| {
                    expansions.push(expansion.text().to_owned());
                    true
                })
                .expect("expand");

            assert!(!expansions.iter().any(|text| text == "消化器内科"));
        }

        #[test]
        fn two_part_segmentation_respects_minimum_reading_chars() {
            let bytes = compact_dictionary_builder::build(HashMap::from([
                ("あいう".to_owned(), vec!["閾値左".to_owned()]),
                ("えおか".to_owned(), vec!["六文字右".to_owned()]),
                ("えおかき".to_owned(), vec!["七文字右".to_owned()]),
            ]));
            let adapter = RustMigemo::from_bytes(bytes.clone())
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);

            let mut six_char_expansions = Vec::new();
            adapter
                .expand("aiueoka", &mut |expansion| {
                    six_char_expansions.push(expansion.text().to_owned());
                    true
                })
                .expect("six-character expansion");
            assert!(
                !six_char_expansions
                    .iter()
                    .any(|text| text == "閾値左六文字右")
            );

            let mut seven_char_expansions = Vec::new();
            adapter
                .expand("aiueokaki", &mut |expansion| {
                    seven_char_expansions.push(expansion.text().to_owned());
                    true
                })
                .expect("seven-character expansion");
            assert!(
                seven_char_expansions
                    .iter()
                    .any(|text| text == "閾値左七文字右")
            );

            let configured = RustMigemo::from_bytes(bytes)
                .expect("fixture dictionary")
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(
                    DictionarySegmentation::TWO_PART.min_reading_chars(6),
                );
            let mut configured_expansions = Vec::new();
            configured
                .expand("aiueoka", &mut |expansion| {
                    configured_expansions.push(expansion.text().to_owned());
                    true
                })
                .expect("configured six-character expansion");
            assert!(
                configured_expansions
                    .iter()
                    .any(|text| text == "閾値左六文字右")
            );
        }

        #[test]
        fn two_part_segmentation_marks_a_completed_romaji_prefix() {
            let adapter = RustMigemo::from_bytes(two_part_dictionary(vec!["消化器"], vec!["内科"]))
                .expect("fixture dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART.boundary_cost(7));
            let mut expansions = Vec::new();

            adapter
                .expand("syokakinaik", &mut |expansion| {
                    expansions.push((
                        expansion.text().to_owned(),
                        expansion.kind(),
                        expansion.cost(),
                    ));
                    true
                })
                .expect("expand");

            assert!(expansions.contains(&(
                "消化器内科".to_owned(),
                InterpretationKind::DictionaryPrefix,
                12,
            )));
        }

        #[test]
        fn two_part_segmentation_propagates_callback_stop() {
            let adapter = RustMigemo::from_bytes(two_part_dictionary(
                vec!["消化器", "消火器"],
                vec!["内科", "内家"],
            ))
            .expect("fixture dictionary")
            .with_reading_variants(ReadingVariants::NONE)
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
            let mut segmented = Vec::new();

            adapter
                .expand("syoukakinaika", &mut |expansion| {
                    if expansion.cost() > 0 {
                        segmented.push(expansion.text().to_owned());
                        return false;
                    }
                    true
                })
                .expect("expand");

            assert_eq!(segmented.len(), 1);
        }

        #[test]
        fn two_part_segmentation_reports_dictionary_value_limit() {
            let adapter =
                RustMigemo::from_bytes(two_part_dictionary(vec!["消化器", "消火器"], vec!["内科"]))
                    .expect("fixture dictionary")
                    .with_reading_variants(ReadingVariants::NONE)
                    .with_dictionary_segmentation(
                        DictionarySegmentation::TWO_PART.max_values_per_part(1),
                    );

            let error = adapter
                .expand("syoukakinaika", &mut |_| true)
                .expect_err("dictionary value truncation must be explicit");

            assert!(
                error
                    .to_string()
                    .contains("exceeded its limit of 1 values for one part")
            );
        }

        #[test]
        fn two_part_segmentation_reports_per_reading_output_limit() {
            let adapter = RustMigemo::from_bytes(two_part_dictionary(
                vec!["消化器", "消火器"],
                vec!["内科", "内家"],
            ))
            .expect("fixture dictionary")
            .with_reading_variants(ReadingVariants::NONE)
            .with_dictionary_segmentation(
                DictionarySegmentation::TWO_PART.max_expansions_per_reading(1),
            );

            let error = adapter
                .expand("syoukakinaika", &mut |_| true)
                .expect_err("joined expansion truncation must be explicit");

            assert!(
                error
                    .to_string()
                    .contains("exceeded its limit of 1 expansions for one reading")
            );
        }
    }
}

#[cfg(feature = "migemo")]
pub use migemo::{DictionarySegmentation, MigemoError, RustMigemo};
