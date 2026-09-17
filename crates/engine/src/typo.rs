//! Bounded typo matching for ASCII alphabetic input.
//!
//! The matcher implements optimal string alignment (OSA), rather than unrestricted
//! Damerau-Levenshtein distance. In particular, a substring that participates in a
//! transposition cannot be edited again by that same transition. The two distances
//! differ for inputs such as `CA` and `ABC`.
//!
//! ASCII alone cannot distinguish romanized Japanese from an English identifier.
//! Callers must therefore select the domain explicitly: tagged romanized readings,
//! or explicitly configured whole-value identifier fields. The lexical guard here
//! is an additional safety boundary.

use std::ops::Range;

use thiserror::Error;

/// Resource and ambiguity limits for one romanized typo match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypoLimits {
    /// Typo correction is disabled below this observed-query length.
    pub min_query_chars: usize,
    pub max_query_chars: usize,
    pub max_candidate_chars: usize,
    /// Maximum number of non-exact operations in an accepted path.
    pub max_edits: u16,
    /// Maximum accumulated operation cost in an accepted path.
    pub max_cost: u32,
    /// Maximum number of OSA matrix cells, including the empty prefixes.
    pub max_dp_cells: usize,
    /// Minimum number of adjacent internal vowels that identifies an
    /// intentional consonant abbreviation rather than an ordinary deletion.
    pub min_omitted_vowels: usize,
    /// Maximum number of adjacent vowels accepted as one abbreviation.
    pub max_omitted_vowels: usize,
}

impl Default for TypoLimits {
    fn default() -> Self {
        Self {
            min_query_chars: 7,
            max_query_chars: 128,
            max_candidate_chars: 128,
            max_edits: 2,
            max_cost: 12,
            max_dp_cells: 16_384,
            min_omitted_vowels: 2,
            max_omitted_vowels: 2,
        }
    }
}

/// Integer costs used by [`match_romaji_typo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypoCosts {
    /// An extra character in the observed input.
    pub insertion: u32,
    /// A character missing from the observed input.
    pub deletion: u32,
    pub substitution: u32,
    pub adjacent_transposition: u32,
    /// An extra repeated character in the observed input.
    pub duplicate_input: u32,
    /// Cost for the first vowel in an omitted internal vowel run.
    pub internal_vowel_omission: u32,
    /// Additional cost for every further vowel in that run.
    pub additional_omitted_vowel: u32,
}

impl Default for TypoCosts {
    fn default() -> Self {
        Self {
            insertion: 4,
            deletion: 4,
            substitution: 5,
            adjacent_transposition: 3,
            duplicate_input: 1,
            internal_vowel_omission: 2,
            additional_omitted_vowel: 1,
        }
    }
}

/// Configuration for bounded OSA matching.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypoConfig {
    pub limits: TypoLimits,
    pub costs: TypoCosts,
}

impl TypoConfig {
    /// Conservative whole-value correction for explicitly selected ASCII
    /// identifier fields. It accepts one ordinary edit on values of at least
    /// seven letters and disables the romaji-specific vowel-run operation.
    #[must_use]
    pub const fn for_ascii_identifier() -> Self {
        Self {
            limits: TypoLimits {
                min_query_chars: 7,
                max_query_chars: 64,
                max_candidate_chars: 64,
                max_edits: 1,
                max_cost: 5,
                max_dp_cells: 4_225,
                min_omitted_vowels: 0,
                max_omitted_vowels: 0,
            },
            costs: TypoCosts {
                insertion: 4,
                deletion: 4,
                substitution: 5,
                adjacent_transposition: 3,
                duplicate_input: 1,
                internal_vowel_omission: 2,
                additional_omitted_vowel: 1,
            },
        }
    }
}

/// The operation represented by one trace step.
///
/// Insertion and deletion are named relative to the observed input: insertion
/// consumes an extra input character, while deletion consumes a character that
/// is present only in the intended candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypoOperation {
    Exact,
    Insertion,
    Deletion,
    Substitution,
    AdjacentTransposition,
    DuplicateInput,
    InternalVowelRunOmission,
}

/// One operation in an alignment trace. Ranges are ASCII character offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypoStep {
    pub operation: TypoOperation,
    pub query_range: Range<usize>,
    pub candidate_range: Range<usize>,
    pub cost: u32,
}

/// Best bounded OSA alignment found for a romanized query and candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypoMatch {
    cost: u32,
    edits: u16,
    steps: Vec<TypoStep>,
}

impl TypoMatch {
    pub fn cost(&self) -> u32 {
        self.cost
    }

    pub fn edits(&self) -> u16 {
        self.edits
    }

    pub fn steps(&self) -> &[TypoStep] {
        &self.steps
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TypoError {
    #[error("romanized query has {actual} characters; limit is {limit}")]
    QueryTooLong { actual: usize, limit: usize },
    #[error("romanized candidate has {actual} characters; limit is {limit}")]
    CandidateTooLong { actual: usize, limit: usize },
    #[error("typo alignment requires {actual} DP cells; limit is {limit}")]
    ResourceLimit { actual: usize, limit: usize },
    #[error("typo alignment was cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    cost: u32,
    edits: u16,
    previous: usize,
    operation: TypoOperation,
    query_start: usize,
    candidate_start: usize,
    step_cost: u32,
}

/// Match an observed romanized query against an intended romanized candidate.
///
/// Non-ASCII text, digits, punctuation, and queries below the configured minimum
/// length are deliberately ineligible and return `Ok(None)`. This keeps typo
/// correction away from numeric identifiers, versions, symbols, and short English
/// fragments. ASCII case is folded before matching.
pub fn match_romaji_typo(
    query: &str,
    candidate: &str,
    config: TypoConfig,
) -> Result<Option<TypoMatch>, TypoError> {
    match_romaji_typo_cancellable(query, candidate, config, || false)
}

/// Cancellable form of [`match_romaji_typo`].
///
/// The callback is checked before allocation, periodically while expanding the
/// matrix, and before returning a result.
pub fn match_romaji_typo_cancellable<F>(
    query: &str,
    candidate: &str,
    config: TypoConfig,
    mut is_cancelled: F,
) -> Result<Option<TypoMatch>, TypoError>
where
    F: FnMut() -> bool,
{
    if is_cancelled() {
        return Err(TypoError::Cancelled);
    }
    if !eligible_romaji(query) || !eligible_romaji(candidate) {
        return Ok(None);
    }

    let query_len = query.len();
    let candidate_len = candidate.len();
    if query_len < config.limits.min_query_chars {
        return Ok(None);
    }
    if query_len > config.limits.max_query_chars {
        return Err(TypoError::QueryTooLong {
            actual: query_len,
            limit: config.limits.max_query_chars,
        });
    }
    if candidate_len > config.limits.max_candidate_chars {
        return Err(TypoError::CandidateTooLong {
            actual: candidate_len,
            limit: config.limits.max_candidate_chars,
        });
    }

    let rows = query_len.saturating_add(1);
    let columns = candidate_len.saturating_add(1);
    let required = rows.saturating_mul(columns);
    if required > config.limits.max_dp_cells {
        return Err(TypoError::ResourceLimit {
            actual: required,
            limit: config.limits.max_dp_cells,
        });
    }

    let query = query.to_ascii_lowercase();
    let candidate = candidate.to_ascii_lowercase();
    let query = query.as_bytes();
    let candidate = candidate.as_bytes();
    let same_consonant_skeleton = consonant_skeleton(query) == consonant_skeleton(candidate);

    let mut matrix = vec![None; required];
    matrix[0] = Some(Cell {
        cost: 0,
        edits: 0,
        previous: 0,
        operation: TypoOperation::Exact,
        query_start: 0,
        candidate_start: 0,
        step_cost: 0,
    });

    let mut processed = 0usize;
    for query_position in 0..=query_len {
        for candidate_position in 0..=candidate_len {
            processed = processed.saturating_add(1);
            if processed.is_multiple_of(256) && is_cancelled() {
                return Err(TypoError::Cancelled);
            }
            let current_index = index(query_position, candidate_position, columns);
            let Some(current) = matrix[current_index] else {
                continue;
            };

            if query_position < query_len && candidate_position < candidate_len {
                let exact = query[query_position] == candidate[candidate_position];
                update(
                    &mut matrix,
                    columns,
                    query_position + 1,
                    candidate_position + 1,
                    current_index,
                    current,
                    if exact {
                        TypoOperation::Exact
                    } else {
                        TypoOperation::Substitution
                    },
                    if exact { 0 } else { config.costs.substitution },
                    query_position,
                    candidate_position,
                    config.limits,
                );
            }

            if query_position < query_len {
                let duplicate_of_previous = query_position > 0
                    && candidate_position > 0
                    && query[query_position] == query[query_position - 1]
                    && query[query_position] == candidate[candidate_position - 1];
                let duplicate_of_next = query_position + 1 < query_len
                    && candidate_position < candidate_len
                    && query[query_position] == query[query_position + 1]
                    && query[query_position] == candidate[candidate_position];
                let duplicate = duplicate_of_previous || duplicate_of_next;
                update(
                    &mut matrix,
                    columns,
                    query_position + 1,
                    candidate_position,
                    current_index,
                    current,
                    if duplicate {
                        TypoOperation::DuplicateInput
                    } else {
                        TypoOperation::Insertion
                    },
                    if duplicate {
                        config.costs.duplicate_input
                    } else {
                        config.costs.insertion
                    },
                    query_position,
                    candidate_position,
                    config.limits,
                );
            }

            if candidate_position < candidate_len {
                update(
                    &mut matrix,
                    columns,
                    query_position,
                    candidate_position + 1,
                    current_index,
                    current,
                    TypoOperation::Deletion,
                    config.costs.deletion,
                    query_position,
                    candidate_position,
                    config.limits,
                );
            }

            if query_position + 1 < query_len
                && candidate_position + 1 < candidate_len
                && query[query_position] == candidate[candidate_position + 1]
                && query[query_position + 1] == candidate[candidate_position]
                && query[query_position] != query[query_position + 1]
            {
                update(
                    &mut matrix,
                    columns,
                    query_position + 2,
                    candidate_position + 2,
                    current_index,
                    current,
                    TypoOperation::AdjacentTransposition,
                    config.costs.adjacent_transposition,
                    query_position,
                    candidate_position,
                    config.limits,
                );
            }

            if same_consonant_skeleton
                && config.limits.min_omitted_vowels > 0
                && config.limits.max_omitted_vowels >= config.limits.min_omitted_vowels
                && candidate_position > 0
                && query_position < query_len
                && candidate_position < candidate_len
                && !is_vowel(candidate[candidate_position - 1])
                && is_vowel(candidate[candidate_position])
            {
                let mut vowel_end = candidate_position;
                while vowel_end < candidate_len
                    && is_vowel(candidate[vowel_end])
                    && vowel_end - candidate_position < config.limits.max_omitted_vowels
                {
                    vowel_end += 1;
                }
                if vowel_end < candidate_len
                    && !is_vowel(candidate[vowel_end])
                    && query[query_position] == candidate[vowel_end]
                    && vowel_end - candidate_position >= config.limits.min_omitted_vowels
                {
                    let omitted = vowel_end - candidate_position;
                    let cost = config.costs.internal_vowel_omission.saturating_add(
                        config
                            .costs
                            .additional_omitted_vowel
                            .saturating_mul(omitted.saturating_sub(1) as u32),
                    );
                    update(
                        &mut matrix,
                        columns,
                        query_position,
                        vowel_end,
                        current_index,
                        current,
                        TypoOperation::InternalVowelRunOmission,
                        cost,
                        query_position,
                        candidate_position,
                        config.limits,
                    );
                }
            }
        }
    }

    if is_cancelled() {
        return Err(TypoError::Cancelled);
    }
    let Some(best) = matrix[index(query_len, candidate_len, columns)] else {
        return Ok(None);
    };
    Ok(Some(reconstruct(
        &matrix,
        columns,
        query_len,
        candidate_len,
        best,
    )))
}

#[allow(clippy::too_many_arguments)]
fn update(
    matrix: &mut [Option<Cell>],
    columns: usize,
    query_position: usize,
    candidate_position: usize,
    previous: usize,
    current: Cell,
    operation: TypoOperation,
    step_cost: u32,
    query_start: usize,
    candidate_start: usize,
    limits: TypoLimits,
) {
    let edits = current
        .edits
        .saturating_add(u16::from(operation != TypoOperation::Exact));
    let cost = current.cost.saturating_add(step_cost);
    if edits > limits.max_edits || cost > limits.max_cost {
        return;
    }

    let next = Cell {
        cost,
        edits,
        previous,
        operation,
        query_start,
        candidate_start,
        step_cost,
    };
    let target = &mut matrix[index(query_position, candidate_position, columns)];
    if target.is_none_or(|existing| cell_rank(next) < cell_rank(existing)) {
        *target = Some(next);
    }
}

fn cell_rank(cell: Cell) -> (u32, u16, u8, usize) {
    (
        cell.cost,
        cell.edits,
        operation_rank(cell.operation),
        cell.previous,
    )
}

fn operation_rank(operation: TypoOperation) -> u8 {
    match operation {
        TypoOperation::Exact => 0,
        TypoOperation::DuplicateInput => 1,
        TypoOperation::InternalVowelRunOmission => 2,
        TypoOperation::AdjacentTransposition => 3,
        TypoOperation::Substitution => 4,
        TypoOperation::Insertion => 5,
        TypoOperation::Deletion => 6,
    }
}

fn reconstruct(
    matrix: &[Option<Cell>],
    columns: usize,
    mut query_position: usize,
    mut candidate_position: usize,
    best: Cell,
) -> TypoMatch {
    let mut steps = Vec::new();
    while query_position != 0 || candidate_position != 0 {
        let current_index = index(query_position, candidate_position, columns);
        let cell = matrix[current_index].expect("reachable traceback cell");
        steps.push(TypoStep {
            operation: cell.operation,
            query_range: cell.query_start..query_position,
            candidate_range: cell.candidate_start..candidate_position,
            cost: cell.step_cost,
        });
        let previous = cell.previous;
        query_position = previous / columns;
        candidate_position = previous % columns;
    }
    steps.reverse();
    TypoMatch {
        cost: best.cost,
        edits: best.edits,
        steps,
    }
}

fn index(query_position: usize, candidate_position: usize, columns: usize) -> usize {
    query_position
        .saturating_mul(columns)
        .saturating_add(candidate_position)
}

fn eligible_romaji(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn is_vowel(byte: u8) -> bool {
    matches!(byte, b'a' | b'e' | b'i' | b'o' | b'u')
}

fn consonant_skeleton(value: &[u8]) -> Vec<u8> {
    value
        .iter()
        .copied()
        .filter(|byte| !is_vowel(*byte))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permissive_unit_config() -> TypoConfig {
        TypoConfig {
            limits: TypoLimits {
                min_query_chars: 1,
                max_query_chars: 64,
                max_candidate_chars: 64,
                max_edits: 16,
                max_cost: 64,
                max_dp_cells: 4_096,
                min_omitted_vowels: 2,
                max_omitted_vowels: 2,
            },
            costs: TypoCosts {
                insertion: 1,
                deletion: 1,
                substitution: 1,
                adjacent_transposition: 1,
                duplicate_input: 1,
                internal_vowel_omission: 1,
                additional_omitted_vowel: 0,
            },
        }
    }

    #[test]
    fn exact_spelling_has_zero_cost() {
        let result = match_romaji_typo("shoukakinaika", "shoukakinaika", TypoConfig::default())
            .expect("match")
            .expect("eligible");
        assert_eq!(result.cost(), 0);
        assert_eq!(result.edits(), 0);
        assert!(
            result
                .steps()
                .iter()
                .all(|step| step.operation == TypoOperation::Exact)
        );
    }

    #[test]
    fn omitted_internal_vowel_run_is_one_bounded_operation() {
        let result = match_romaji_typo("shkakinaika", "shoukakinaika", TypoConfig::default())
            .expect("match")
            .expect("eligible");
        assert_eq!(result.edits(), 1);
        assert_eq!(result.cost(), 3);
        let omission = result
            .steps()
            .iter()
            .find(|step| step.operation == TypoOperation::InternalVowelRunOmission)
            .expect("vowel omission trace");
        assert_eq!(omission.query_range, 2..2);
        assert_eq!(omission.candidate_range, 2..4);
    }

    #[test]
    fn one_missing_internal_vowel_remains_an_ordinary_deletion() {
        let result = match_romaji_typo("pushbike", "pushobike", TypoConfig::default())
            .expect("match")
            .expect("eligible");
        assert!(
            result
                .steps()
                .iter()
                .any(|step| step.operation == TypoOperation::Deletion)
        );
        assert!(
            result
                .steps()
                .iter()
                .all(|step| step.operation != TypoOperation::InternalVowelRunOmission)
        );
        assert_eq!(result.cost(), TypoCosts::default().deletion);
    }

    #[test]
    fn trace_distinguishes_supported_operations() {
        let config = permissive_unit_config();
        let cases = [
            ("romajii", "romaji", TypoOperation::DuplicateInput),
            ("romajix", "romaji", TypoOperation::Insertion),
            ("romaj", "romaji", TypoOperation::Deletion),
            ("romajx", "romaji", TypoOperation::Substitution),
            ("romaij", "romaji", TypoOperation::AdjacentTransposition),
        ];
        for (query, candidate, expected) in cases {
            let result = match_romaji_typo(query, candidate, config)
                .expect("match")
                .expect("eligible");
            assert!(
                result.steps().iter().any(|step| step.operation == expected),
                "missing {expected:?} in {query:?} -> {candidate:?}: {:?}",
                result.steps()
            );
        }
    }

    #[test]
    fn short_numeric_symbol_and_non_ascii_inputs_are_guarded() {
        let config = TypoConfig::default();
        for (query, candidate) in [
            ("shkaki", "shoukaki"),
            ("shkaki2", "shoukaki"),
            ("v1.2name", "versionname"),
            ("c++naika", "cplusplusnaika"),
            ("しょうかき", "shoukaki"),
        ] {
            assert_eq!(
                match_romaji_typo(query, candidate, config).expect("guarded"),
                None,
                "{query:?} must not enter typo matching"
            );
        }
    }

    #[test]
    fn all_expensive_dimensions_are_bounded() {
        let mut config = TypoConfig::default();
        config.limits.max_query_chars = 7;
        assert_eq!(
            match_romaji_typo("abcdefgh", "abcdefgh", config),
            Err(TypoError::QueryTooLong {
                actual: 8,
                limit: 7
            })
        );

        config.limits.max_query_chars = 8;
        config.limits.max_candidate_chars = 7;
        assert_eq!(
            match_romaji_typo("abcdefgh", "abcdefgh", config),
            Err(TypoError::CandidateTooLong {
                actual: 8,
                limit: 7
            })
        );

        config.limits.max_candidate_chars = 8;
        config.limits.max_dp_cells = 80;
        assert_eq!(
            match_romaji_typo("abcdefgh", "abcdefgh", config),
            Err(TypoError::ResourceLimit {
                actual: 81,
                limit: 80
            })
        );

        let mut strict = permissive_unit_config();
        strict.limits.max_edits = 0;
        assert_eq!(
            match_romaji_typo("romajx", "romaji", strict).expect("bounded"),
            None
        );
        strict.limits.max_edits = 8;
        strict.limits.max_cost = 0;
        assert_eq!(
            match_romaji_typo("romajx", "romaji", strict).expect("bounded"),
            None
        );
    }

    #[test]
    fn cancellation_is_observed() {
        assert_eq!(
            match_romaji_typo_cancellable(
                "shkakinaika",
                "shoukakinaika",
                TypoConfig::default(),
                || true
            ),
            Err(TypoError::Cancelled)
        );
    }

    #[test]
    fn osa_is_not_unrestricted_damerau_levenshtein() {
        let osa = match_romaji_typo("CA", "ABC", permissive_unit_config())
            .expect("match")
            .expect("eligible");
        assert_eq!(osa.cost(), 3);
        assert_eq!(unrestricted_damerau_levenshtein(b"CA", b"ABC"), 2);
    }

    // Straightforward Lowrance-Wagner recurrence, kept test-only to pin the
    // semantic distinction between the production OSA matcher and unrestricted DL.
    fn unrestricted_damerau_levenshtein(left: &[u8], right: &[u8]) -> usize {
        use std::collections::HashMap;

        let maximum = left.len() + right.len();
        let rows = left.len() + 2;
        let columns = right.len() + 2;
        let mut distance = vec![vec![0; columns]; rows];
        distance[0][0] = maximum;
        for index in 0..=left.len() {
            distance[index + 1][0] = maximum;
            distance[index + 1][1] = index;
        }
        for index in 0..=right.len() {
            distance[0][index + 1] = maximum;
            distance[1][index + 1] = index;
        }

        let mut last_row = HashMap::new();
        for left_index in 1..=left.len() {
            let mut last_match_column = 0;
            for right_index in 1..=right.len() {
                let matching_row = *last_row.get(&right[right_index - 1]).unwrap_or(&0);
                let matching_column = last_match_column;
                let substitution = usize::from(left[left_index - 1] != right[right_index - 1]);
                if substitution == 0 {
                    last_match_column = right_index;
                }
                distance[left_index + 1][right_index + 1] = (distance[left_index][right_index]
                    + substitution)
                    .min(distance[left_index + 1][right_index] + 1)
                    .min(distance[left_index][right_index + 1] + 1)
                    .min(
                        distance[matching_row][matching_column]
                            + (left_index - matching_row - 1)
                            + 1
                            + (right_index - matching_column - 1),
                    );
            }
            last_row.insert(left[left_index - 1], left_index);
        }
        distance[left.len() + 1][right.len() + 1]
    }
}
