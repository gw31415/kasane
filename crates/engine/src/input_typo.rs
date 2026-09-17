//! Conservative, bounded input-side correction before Japanese expansion.
//!
//! This is a fallback for a failed romaji interpretation, rather than a
//! normalization of every query. The original spelling is always expanded
//! first. In particular, valid IME spellings such as `tamitti` must keep their
//! exact interpretation and avoid a cloud of weaker corrections.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use crate::japanese::{Expansion, ExpansionError, JapaneseExpander, SharedExpansion};
use crate::model::{InterpretationKind, TransformationReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputTypoCosts {
    /// A recognized vowel-free romaji abbreviation such as `shkaki`.
    /// The resulting path is restricted to dictionary-exact output.
    pub vowel_insert: u32,
    pub repeated_key: u32,
    pub transposition: u32,
    pub adjacent_key: u32,
}

impl Default for InputTypoCosts {
    fn default() -> Self {
        Self {
            vowel_insert: 18,
            repeated_key: 14,
            transposition: 20,
            adjacent_key: 24,
        }
    }
}

/// Search budgets for the input-side correction fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputTypoLimits {
    pub min_chars: usize,
    pub max_chars: usize,
    pub max_spellings: usize,
}

impl Default for InputTypoLimits {
    fn default() -> Self {
        Self {
            min_chars: 7,
            max_chars: 64,
            max_spellings: 32,
        }
    }
}

#[derive(Debug)]
pub struct TypoExpanding<E> {
    inner: E,
    costs: InputTypoCosts,
    limits: InputTypoLimits,
}

impl<E> TypoExpanding<E> {
    #[must_use]
    pub fn new(inner: E) -> Self {
        Self {
            inner,
            costs: InputTypoCosts::default(),
            limits: InputTypoLimits::default(),
        }
    }

    #[must_use]
    pub const fn with_costs(mut self, costs: InputTypoCosts) -> Self {
        self.costs = costs;
        self
    }

    #[must_use]
    pub const fn with_limits(mut self, limits: InputTypoLimits) -> Self {
        self.limits = limits;
        self
    }

    #[must_use]
    pub fn inner(&self) -> &E {
        &self.inner
    }

    #[must_use]
    pub fn into_inner(self) -> E {
        self.inner
    }
}

enum SharedSink<'a> {
    CompleteStrings,
    Graphs(&'a mut dyn FnMut(SharedExpansion) -> bool),
}

impl<E: JapaneseExpander> TypoExpanding<E> {
    fn expand_internal(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        mut shared_sink: SharedSink<'_>,
    ) -> Result<(), ExpansionError> {
        // The expander's regular IME/dictionary paths retain their own costs
        // and provenance. A false callback must stop both the inner expander
        // and every subsequent fallback spelling.
        let stopped = Cell::new(false);
        let exact_interpretation = Cell::new(false);
        let emit = RefCell::new(emit);
        let mut emit_expansion = |expansion: Expansion<'_>| {
            if expansion.kind() == InterpretationKind::DictionaryExact
                || (expansion.kind() == InterpretationKind::Kana
                    && !expansion
                        .text()
                        .bytes()
                        .any(|byte| byte.is_ascii_alphabetic()))
            {
                exact_interpretation.set(true);
            }
            let accepted = (emit.borrow_mut())(expansion);
            stopped.set(stopped.get() || !accepted);
            accepted
        };
        match &mut shared_sink {
            SharedSink::CompleteStrings => self.inner.expand(term, &mut emit_expansion)?,
            SharedSink::Graphs(emit_shared) => {
                self.inner
                    .expand_for_query(term, &mut emit_expansion, &mut |graph| {
                        if graph.has_exact_interpretation() {
                            exact_interpretation.set(true);
                        }
                        let accepted = (**emit_shared)(graph);
                        stopped.set(stopped.get() || !accepted);
                        accepted
                    })?;
            }
        }
        if stopped.get() || exact_interpretation.get() || !eligible(term, self.limits) {
            return Ok(());
        }

        let spellings = corrected_spellings(term, self.costs, self.limits)?;
        for (spelling, correction_cost, correction_reason) in spellings {
            if correction_reason != TransformationReason::ConsonantAbbreviation
                && !(emit.borrow_mut())(
                    Expansion::owned(spelling.clone(), InterpretationKind::Literal)
                        .additional_cost(correction_cost)
                        .reason(correction_reason),
                )
            {
                return Ok(());
            }
            let mut emit_corrected = |expansion: Expansion<'_>| {
                if correction_reason == TransformationReason::ConsonantAbbreviation
                    && expansion.kind() != InterpretationKind::DictionaryExact
                {
                    return true;
                }
                let combined_cost = expansion.cost().saturating_add(correction_cost);
                let accepted = (emit.borrow_mut())(
                    expansion
                        .additional_cost(combined_cost)
                        .reason(correction_reason),
                );
                stopped.set(stopped.get() || !accepted);
                accepted
            };
            match &mut shared_sink {
                SharedSink::CompleteStrings => {
                    self.inner.expand(&spelling, &mut emit_corrected)?;
                }
                SharedSink::Graphs(emit_shared) => {
                    self.inner.expand_for_query(
                        &spelling,
                        &mut emit_corrected,
                        &mut |mut graph| {
                            if correction_reason == TransformationReason::ConsonantAbbreviation
                                && !graph.retain_dictionary_exact()
                            {
                                return true;
                            }
                            graph.add_cost_and_reason(correction_cost, correction_reason);
                            let accepted = (**emit_shared)(graph);
                            stopped.set(stopped.get() || !accepted);
                            accepted
                        },
                    )?;
                }
            }
            if stopped.get() {
                return Ok(());
            }
        }
        Ok(())
    }
}

impl<E: JapaneseExpander> JapaneseExpander for TypoExpanding<E> {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        self.expand_internal(term, emit, SharedSink::CompleteStrings)
    }

    fn expand_for_query(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        self.expand_internal(term, emit, SharedSink::Graphs(emit_shared))
    }

    fn shared_expansions_for_query(
        &self,
        term: &str,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        // The mixed-input route already bypassed typo fallback before shared
        // dictionary lattices existed. Preserve that contract and forward the
        // inner expander's independent shared routes only.
        self.inner.shared_expansions_for_query(term, emit_shared)
    }

    fn shared_mixed_kana_segments<'a>(&'a self, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
        // Input correction is restricted to complete ASCII terms; a Han/kana
        // literal between roman runs has no correction route to preserve.
        self.inner.shared_mixed_kana_segments(term)
    }

    fn generation(&self) -> u64 {
        // Both the dictionary/IME revision and local correction parameters
        // must invalidate the compiled-query cache.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for number in [
            self.inner.generation(),
            u64::from(self.costs.vowel_insert),
            u64::from(self.costs.repeated_key),
            u64::from(self.costs.transposition),
            u64::from(self.costs.adjacent_key),
            self.limits.min_chars as u64,
            self.limits.max_chars as u64,
            self.limits.max_spellings as u64,
        ] {
            for byte in number.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        hash
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        self.inner.retained_payload_bytes().map(|bytes| {
            bytes + std::mem::size_of::<InputTypoCosts>() + std::mem::size_of::<InputTypoLimits>()
        })
    }
}

fn eligible(term: &str, limits: InputTypoLimits) -> bool {
    let bytes = term.as_bytes();
    if bytes.len() < limits.min_chars
        || bytes.len() > limits.max_chars
        || !bytes.iter().all(u8::is_ascii_alphabetic)
    {
        return false;
    }
    let mut vowels = 0;
    let mut consonants = 0;
    for &byte in bytes {
        if is_vowel(byte) {
            vowels += 1;
        } else {
            consonants += 1;
        }
    }
    // Most ordinary English identifiers and short prefixes should not enter
    // a broad edit neighborhood. Corrected romaji commonly ends at a vowel.
    is_vowel(*bytes.last().expect("eligible input has a minimum length"))
        && vowels >= 3
        && consonants >= 3
        && has_leading_consonant_abbreviation(term)
}

fn corrected_spellings(
    term: &str,
    costs: InputTypoCosts,
    limits: InputTypoLimits,
) -> Result<Vec<(String, u32, TransformationReason)>, ExpansionError> {
    let bytes = term.as_bytes();
    let mut variants = Vec::<(String, u32, TransformationReason)>::new();
    let mut seen = HashSet::<String>::new();

    // An omitted vowel between a romanized syllable and the next consonant.
    // For `shkakinaika`, `shokakinaika` is enough: the reading-variants layer
    // then supplies the omitted long `u` in `shoukakinaika`.
    for index in 1..bytes.len() {
        if index != 2 || !is_consonant(bytes[index]) || !is_consonant(bytes[index - 1]) {
            continue;
        }
        let vowel =
            if index >= 2 && bytes[index - 1] == b'h' && matches!(bytes[index - 2], b's' | b'c') {
                b'o'
            } else if index >= 2 && bytes[index - 2] == b't' && bytes[index - 1] == b's' {
                b'u'
            } else {
                continue;
            };
        let mut spelling = bytes.to_vec();
        spelling.insert(index, vowel);
        add_variant(
            &mut variants,
            &mut seen,
            term,
            spelling,
            costs.vowel_insert,
            TransformationReason::ConsonantAbbreviation,
            limits,
        )?;
    }
    if !variants.is_empty() {
        // A recognizable omitted-vowel cluster provides stronger evidence
        // than guessing at unrelated positions and keyboard keys.
        return Ok(variants);
    }

    // Doubled vowels and three-or-more doubled consonants are plausible key
    // repeats. A normal doubled consonant (促音) is deliberately preserved.
    for index in 1..bytes.len() {
        if bytes[index] != bytes[index - 1] {
            continue;
        }
        if !(is_vowel(bytes[index]) || (index >= 2 && bytes[index - 2] == bytes[index - 1])) {
            continue;
        }
        let mut spelling = bytes.to_vec();
        spelling.remove(index);
        add_variant(
            &mut variants,
            &mut seen,
            term,
            spelling,
            costs.repeated_key,
            TransformationReason::Typo,
            limits,
        )?;
    }
    if !variants.is_empty() {
        return Ok(variants);
    }

    // A single adjacent transposition. Do not transpose the characters of a
    // recognized romaji digraph, since that is almost never an IME typo.
    for index in 0..bytes.len() - 1 {
        if bytes[index] == bytes[index + 1] || is_romaji_digraph(bytes[index], bytes[index + 1]) {
            continue;
        }
        let mut spelling = bytes.to_vec();
        spelling.swap(index, index + 1);
        add_variant(
            &mut variants,
            &mut seen,
            term,
            spelling,
            costs.transposition,
            TransformationReason::Typo,
            limits,
        )?;
    }

    // Exactly one representative horizontal QWERTY neighbor at each key.
    // The device-specific confusion model can be replaced later without
    // applying a global keyboard layout to every query.
    for index in 0..bytes.len() {
        if let Some(neighbor) = adjacent_key(bytes[index]) {
            let mut spelling = bytes.to_vec();
            spelling[index] = neighbor;
            add_variant(
                &mut variants,
                &mut seen,
                term,
                spelling,
                costs.adjacent_key,
                TransformationReason::Typo,
                limits,
            )?;
        }
    }

    variants.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    Ok(variants)
}

fn add_variant(
    variants: &mut Vec<(String, u32, TransformationReason)>,
    seen: &mut HashSet<String>,
    original: &str,
    spelling: Vec<u8>,
    cost: u32,
    reason: TransformationReason,
    limits: InputTypoLimits,
) -> Result<(), ExpansionError> {
    let value = String::from_utf8(spelling).expect("correction preserves ASCII letters");
    if value == original || !seen.insert(value.clone()) {
        return Ok(());
    }
    if variants.len() >= limits.max_spellings {
        return Err(ExpansionError::new(format!(
            "input-side typo correction exceeded its limit of {} spellings",
            limits.max_spellings
        )));
    }
    variants.push((value, cost, reason));
    Ok(())
}

const fn is_vowel(byte: u8) -> bool {
    matches!(byte.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u')
}

const fn is_consonant(byte: u8) -> bool {
    byte.is_ascii_alphabetic() && !is_vowel(byte)
}

pub(crate) fn has_leading_consonant_abbreviation(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_alphabetic) {
        return false;
    }
    let first = bytes[0].to_ascii_lowercase();
    let second = bytes[1].to_ascii_lowercase();
    let third = bytes[2].to_ascii_lowercase();
    matches!((first, second), (b's' | b'c', b'h') | (b't', b's')) && is_consonant(third)
}

const fn is_romaji_digraph(first: u8, second: u8) -> bool {
    matches!(
        (first.to_ascii_lowercase(), second.to_ascii_lowercase()),
        (b's' | b'c', b'h')
            | (b't', b's')
            | (
                b'k' | b's' | b't' | b'n' | b'h' | b'm' | b'r' | b'g' | b'j' | b'b' | b'p',
                b'y'
            )
    )
}

const fn adjacent_key(byte: u8) -> Option<u8> {
    // A deterministic, small baseline; later usage data should replace it.
    let lower = byte.to_ascii_lowercase();
    let replacement = match lower {
        b'q' => b'w',
        b'w' => b'e',
        b'e' => b'r',
        b'r' => b't',
        b't' => b'y',
        b'y' => b'u',
        b'u' => b'i',
        b'i' => b'o',
        b'o' => b'p',
        b'p' => b'o',
        b'a' => b's',
        b's' => b'd',
        b'd' => b'f',
        b'f' => b'g',
        b'g' => b'h',
        b'h' => b'j',
        b'j' => b'k',
        b'k' => b'l',
        b'l' => b'k',
        b'z' => b'x',
        b'x' => b'c',
        b'c' => b'v',
        b'v' => b'b',
        b'b' => b'n',
        b'n' => b'm',
        b'm' => b'n',
        _ => return None,
    };
    Some(if byte.is_ascii_uppercase() {
        replacement.to_ascii_uppercase()
    } else {
        replacement
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "migemo")]
    use std::collections::HashMap;

    use crate::japanese::{LiteralOnly, StaticExpander};

    use super::*;

    fn collect<E: JapaneseExpander>(
        expander: &E,
        term: &str,
    ) -> Vec<(String, InterpretationKind, u32)> {
        let mut values = Vec::new();
        expander
            .expand(term, &mut |expansion| {
                values.push((
                    expansion.text().to_owned(),
                    expansion.kind(),
                    expansion.cost(),
                ));
                true
            })
            .expect("bounded fixture expansion");
        values
    }

    fn collect_with_reason<E: JapaneseExpander>(
        expander: &E,
        term: &str,
    ) -> Vec<(
        String,
        InterpretationKind,
        u32,
        Option<TransformationReason>,
    )> {
        let mut values = Vec::new();
        expander
            .expand(term, &mut |expansion| {
                values.push((
                    expansion.text().to_owned(),
                    expansion.kind(),
                    expansion.cost(),
                    expansion.transformation_reason(),
                ));
                true
            })
            .expect("bounded fixture expansion");
        values
    }

    #[test]
    fn consonant_abbreviation_is_distinct_and_dictionary_scoped() {
        let inner = StaticExpander::new()
            .with(
                "shokakinaika",
                "消化器内科",
                InterpretationKind::DictionaryExact,
            )
            .with(
                "pushobike",
                "ぷしょびけ",
                InterpretationKind::DictionaryExact,
            );
        let expander = TypoExpanding::new(inner);

        let abbreviation = collect_with_reason(&expander, "shkakinaika");
        assert_eq!(
            abbreviation,
            vec![(
                "消化器内科".to_owned(),
                InterpretationKind::DictionaryExact,
                InputTypoCosts::default().vowel_insert,
                Some(TransformationReason::ConsonantAbbreviation),
            )]
        );

        assert!(collect_with_reason(&expander, "pushbike").is_empty());
    }

    #[test]
    fn eligible_spelling_has_a_bounded_vowel_repair() {
        let values = corrected_spellings(
            "shkakinaika",
            InputTypoCosts::default(),
            InputTypoLimits::default(),
        )
        .expect("bounded corrections");
        assert!(values.iter().any(|(value, cost, reason)| {
            value == "shokakinaika"
                && *cost == InputTypoCosts::default().vowel_insert
                && *reason == TransformationReason::ConsonantAbbreviation
        }));
        assert!(values.len() <= InputTypoLimits::default().max_spellings);
    }

    #[test]
    fn valid_ime_path_and_protected_inputs_do_not_expand() {
        let inner = StaticExpander::new().with("tamitti", "たみっち", InterpretationKind::Kana);
        let expander = TypoExpanding::new(inner);
        assert_eq!(
            collect(&expander, "tamitti"),
            vec![("たみっち".to_owned(), InterpretationKind::Kana, 0)]
        );
        for input in ["shkaki", "2mg", "20mg", "v1.2", "v1.3", "C++", "typescript"] {
            assert!(
                collect(&TypoExpanding::new(LiteralOnly), input).is_empty(),
                "{input}"
            );
        }
    }

    #[test]
    fn callback_stop_does_not_launch_correction() {
        let inner = StaticExpander::new().with(
            "shkakinaika",
            "shkakinaika-prefix",
            InterpretationKind::DictionaryPrefix,
        );
        let mut received = Vec::new();
        TypoExpanding::new(inner)
            .expand("shkakinaika", &mut |expansion| {
                received.push(expansion.text().to_owned());
                false
            })
            .expect("callback stop is not an error");
        assert_eq!(received, ["shkakinaika-prefix"]);
    }

    #[test]
    fn correction_budget_failure_is_explicit() {
        let expander = TypoExpanding::new(LiteralOnly).with_limits(InputTypoLimits {
            max_spellings: 0,
            ..InputTypoLimits::default()
        });
        let error = expander
            .expand("shkakinaika", &mut |_| true)
            .expect_err("zero spellings is insufficient");
        assert!(error.to_string().contains("limit of 0 spellings"));
    }

    #[test]
    fn settings_are_part_of_generation() {
        let base = TypoExpanding::new(StaticExpander::new());
        let changed_limits =
            TypoExpanding::new(StaticExpander::new()).with_limits(InputTypoLimits {
                max_spellings: 16,
                ..InputTypoLimits::default()
            });
        let changed_inner =
            TypoExpanding::new(StaticExpander::new().with("a", "あ", InterpretationKind::Kana));
        assert_ne!(base.generation(), changed_limits.generation());
        assert_ne!(base.generation(), changed_inner.generation());
    }

    #[cfg(feature = "migemo")]
    #[test]
    fn corrected_romaji_reaches_a_split_dictionary_compound() {
        use crate::japanese::{DictionarySegmentation, ReadingVariants, RustMigemo};
        use rustmigemo::migemo::compact_dictionary_builder;

        let dictionary = compact_dictionary_builder::build(HashMap::from([
            (
                "しょうかき".to_owned(),
                vec!["消化器".to_owned(), "消火器".to_owned()],
            ),
            ("ないか".to_owned(), vec!["内科".to_owned()]),
        ]));
        let migemo = RustMigemo::from_bytes(dictionary)
            .expect("fixture dictionary")
            .with_reading_variants(ReadingVariants::COMMON)
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
        let values = collect(&TypoExpanding::new(migemo), "shkakinaika");
        assert!(
            values.iter().any(|(value, kind, cost)| {
                value == "消化器内科"
                    && *kind == InterpretationKind::DictionaryExact
                    && *cost >= InputTypoCosts::default().vowel_insert
            }),
            "{values:?}"
        );
    }
}
