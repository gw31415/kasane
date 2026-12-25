use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use thiserror::Error;

#[cfg(test)]
use crate::align::NeverCancelled;
use crate::align::{
    AlignError, AlignmentQuality, AlignmentSummary, Cancellation, ScoreScratch, match_cancellable,
    match_cannot_fail, trace_cancellable,
};
use crate::japanese::is_han;
use crate::japanese::{ReadingVariants, omitted_long_vowel_extensions};
use crate::joint;
use crate::model::{
    AlignmentCosts, AndAggregation, FeatureCosts, FieldId, Highlight, InterpretationKind,
    MatchEvidence, MatchQuality, RankTier, Score, SearchProfile, TransformationReason,
};
use crate::normalize::{PreparedText, highlight_ranges};
use crate::query::{QueryProgram, TermMatch, TermProgram};
use crate::representation::{Confidence, OriginSpan, RepresentationKind};
use crate::store::{PreparedItem, PreparedRepresentation};
use crate::typo::{TypoConfig, TypoError, TypoMatch, match_romaji_typo_cancellable};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub(crate) enum RankError {
    #[error(transparent)]
    Alignment(#[from] AlignError),
    #[error("score overflow")]
    ScoreOverflow,
    #[error("the winning alignment no longer matches its score")]
    InconsistentTrace,
    #[error(transparent)]
    Typo(#[from] TypoError),
}

#[derive(Debug, Clone, Copy)]
struct FieldChoice {
    target: ChoiceTarget,
    alignment: ChoiceAlignment,
    tier: RankTier,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChoiceTarget {
    Original {
        field_index: usize,
        value_index: usize,
    },
    Representation {
        representation_index: usize,
    },
}

impl ChoiceTarget {
    fn order_key(self) -> (u8, usize, usize) {
        match self {
            Self::Original {
                field_index,
                value_index,
            } => (0, field_index, value_index),
            Self::Representation {
                representation_index,
            } => (1, representation_index, 0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChoiceAlignment {
    Graph(AlignmentSummary),
    Joint(AlignmentSummary),
    ReadingLiteral(AlignmentSummary),
    Typo { cost: u32, edits: u16 },
}

impl ChoiceAlignment {
    fn cost(self) -> u32 {
        match self {
            Self::Graph(summary) | Self::Joint(summary) | Self::ReadingLiteral(summary) => {
                summary.cost
            }
            Self::Typo { cost, .. } => cost,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeSurface {
    Original,
    Representation(RepresentationKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeMatch {
    pub cost: u32,
    pub surface: ProbeSurface,
    pub interpretation: Option<InterpretationKind>,
    pub typing_correction: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TermProbe {
    pub match_kind: TermMatch,
    pub outcome: Result<Option<ProbeMatch>, RankError>,
}

#[derive(Debug)]
pub(crate) struct TracedResult {
    pub highlights: Vec<Highlight>,
    pub evidence: Vec<MatchEvidence>,
}

#[cfg(test)]
pub(crate) fn score_item(
    scratch: &mut ScoreScratch,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
) -> Result<Option<Score>, RankError> {
    score_item_cancellable(scratch, program, item, profile, &NeverCancelled)
}

pub(crate) fn score_item_cancellable<C>(
    scratch: &mut ScoreScratch,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    cancellation: &C,
) -> Result<Option<Score>, RankError>
where
    C: Cancellation,
{
    score_item_in_order(
        scratch,
        program,
        item,
        profile,
        cancellation,
        program.scoring_order().iter().copied(),
    )
}

fn score_item_in_order<C, I>(
    scratch: &mut ScoreScratch,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    cancellation: &C,
    order: I,
) -> Result<Option<Score>, RankError>
where
    C: Cancellation,
    I: IntoIterator<Item = usize>,
{
    let mut total = 0u32;
    let single_term = program.terms().len() == 1;
    let mut score_tier = RankTier::ORIGINAL_EXACT;
    let mut bindings = BTreeSet::new();
    let mut deferred_error = None;
    for term_index in order {
        if cancellation.is_cancelled() {
            return Err(AlignError::Cancelled.into());
        }
        let term = &program.terms()[term_index];
        let Some((term_cost, choice)) = (match best_field(
            scratch,
            term,
            program,
            item,
            profile,
            single_term,
            cancellation,
        ) {
            Ok(choice) => choice,
            Err(error @ RankError::Alignment(AlignError::Cancelled)) => return Err(error),
            Err(error) => {
                deferred_error.get_or_insert(error);
                continue;
            }
        }) else {
            return Ok(None);
        };
        if single_term {
            score_tier = choice.tier;
        } else {
            score_tier = score_tier.max(choice.tier);
            match choice_binding(item, &choice) {
                Ok(binding) => {
                    bindings.insert(binding);
                }
                Err(error) => {
                    deferred_error.get_or_insert(error);
                    continue;
                }
            }
        }
        match total.checked_add(term_cost) {
            Some(next) => total = next,
            None => {
                deferred_error.get_or_insert(RankError::ScoreOverflow);
            }
        }
    }
    if let Some(error) = deferred_error {
        return Err(error);
    }
    let (score_tier, total) =
        finish_and_aggregation(score_tier, total, &bindings, profile, single_term)?;
    Ok(Some(Score::ranked(score_tier, total)))
}

#[cfg(test)]
fn score_item_input_order(
    scratch: &mut ScoreScratch,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
) -> Result<Option<Score>, RankError> {
    score_item_in_order(
        scratch,
        program,
        item,
        profile,
        &NeverCancelled,
        0..program.terms().len(),
    )
}

fn choice_binding(
    item: &PreparedItem,
    choice: &FieldChoice,
) -> Result<(FieldId, usize), RankError> {
    match choice.target {
        ChoiceTarget::Original {
            field_index,
            value_index,
        } => Ok((
            item.fields
                .get(field_index)
                .ok_or(RankError::InconsistentTrace)?
                .id
                .clone(),
            value_index,
        )),
        ChoiceTarget::Representation {
            representation_index,
        } => {
            let origin = item
                .representations
                .get(representation_index)
                .and_then(|representation| representation.origins.first())
                .ok_or(RankError::InconsistentTrace)?;
            Ok((origin.field_id().clone(), origin.value_index()))
        }
    }
}

fn finish_and_aggregation(
    score_tier: RankTier,
    total: u32,
    bindings: &BTreeSet<(FieldId, usize)>,
    profile: &SearchProfile,
    single_term: bool,
) -> Result<(RankTier, u32), RankError> {
    if single_term {
        return Ok((score_tier, total));
    }
    match profile.and_aggregation_config() {
        AndAggregation::Sum => Ok((RankTier::GENERAL, total)),
        AndAggregation::WorstTier { value_switch_cost } => {
            let switches = u32::try_from(bindings.len().saturating_sub(1))
                .map_err(|_| RankError::ScoreOverflow)?;
            let aggregation_cost = value_switch_cost
                .checked_mul(switches)
                .ok_or(RankError::ScoreOverflow)?;
            Ok((
                score_tier,
                total
                    .checked_add(aggregation_cost)
                    .ok_or(RankError::ScoreOverflow)?,
            ))
        }
    }
}

/// Rechecks every AND term against one prepared item using the same matcher as
/// normal scoring. Normal scoring stops at the first unmatched term; this
/// on-demand probe deliberately continues so other missing terms are visible.
pub(crate) fn probe_item_terms<C: Cancellation>(
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    cancellation: &C,
) -> Vec<TermProbe> {
    let mut scratch = ScoreScratch::default();
    let single_term = program.terms().len() == 1;
    program
        .terms()
        .iter()
        .map(|term| {
            let outcome = best_field(
                &mut scratch,
                term,
                program,
                item,
                profile,
                single_term,
                cancellation,
            )
            .map(|choice| {
                choice.map(|(cost, choice)| {
                    let surface = match choice.target {
                        ChoiceTarget::Original { .. } => ProbeSurface::Original,
                        ChoiceTarget::Representation {
                            representation_index,
                        } => ProbeSurface::Representation(
                            item.representations[representation_index].kind,
                        ),
                    };
                    let (interpretation, typing_correction) = match choice.alignment {
                        ChoiceAlignment::Graph(summary)
                        | ChoiceAlignment::Joint(summary)
                        | ChoiceAlignment::ReadingLiteral(summary) => {
                            (Some(summary.interpretation), false)
                        }
                        ChoiceAlignment::Typo { .. } => (None, true),
                    };
                    ProbeMatch {
                        cost,
                        surface,
                        interpretation,
                        typing_correction,
                    }
                })
            });
            TermProbe {
                match_kind: term.match_kind,
                outcome,
            }
        })
        .collect()
}

fn best_field<C>(
    scratch: &mut ScoreScratch,
    term: &TermProgram,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    allow_protected_tier: bool,
    cancellation: &C,
) -> Result<Option<(u32, FieldChoice)>, RankError>
where
    C: Cancellation,
{
    let mut best: Option<(u32, FieldChoice, FieldId, usize)> = None;
    let mut joint_limit = None;
    for (field_index, field) in item.fields.iter().enumerate() {
        let field_cost = profile.cost_for(&field.id);
        for (value_index, value) in field.values.iter().enumerate() {
            // A value longer than every accepted path is neither an exact
            // alignment nor, unless equal to the query, a protected original:
            // its choice is at best (WORD, field_cost).
            let cannot_win = value.chars().len() > term.graph.longest_path_chars()
                && best.as_ref().is_some_and(|(cost, choice, ..)| {
                    (choice.tier, *cost) < (RankTier::WORD, field_cost)
                })
                && term.original != value.original()
                && match_cannot_fail(
                    &term.graph,
                    value.chars().len(),
                    profile.costs(),
                    program.limits().max_dp_cells,
                    term.match_kind,
                    field_cost,
                );
            let alignment = if cannot_win {
                None
            } else {
                match_cancellable(
                    scratch,
                    &term.graph,
                    value,
                    profile.costs(),
                    program.limits().max_dp_cells,
                    term.match_kind,
                    cancellation,
                )?
            };
            if let Some(alignment) = alignment {
                let combined = alignment
                    .cost
                    .checked_add(field_cost)
                    .ok_or(RankError::ScoreOverflow)?;
                let tier = rank_tier(
                    term,
                    value,
                    &field.id,
                    profile,
                    allow_protected_tier,
                    alignment,
                );
                let choice = FieldChoice {
                    target: ChoiceTarget::Original {
                        field_index,
                        value_index,
                    },
                    alignment: ChoiceAlignment::Graph(alignment),
                    tier,
                };
                consider_choice(&mut best, combined, choice, &field.id, value_index);
            }

            let Some(config) = profile.identifier_typo_config(&field.id) else {
                continue;
            };
            if !eligible_identifier_typo(term, value, config) {
                continue;
            }
            let corrected =
                match_romaji_typo_cancellable(&term.original, value.original(), config, || {
                    cancellation.is_cancelled()
                });
            let Some(corrected) = (match corrected {
                Err(TypoError::Cancelled) => return Err(AlignError::Cancelled.into()),
                Err(other) => return Err(other.into()),
                Ok(result) => result,
            }) else {
                continue;
            };
            // Exact and case-folded exact values already have stronger graph
            // tiers. The identifier route exists only to explain real edits.
            if corrected.edits() == 0 {
                continue;
            }
            let choice = FieldChoice {
                target: ChoiceTarget::Original {
                    field_index,
                    value_index,
                },
                alignment: ChoiceAlignment::Typo {
                    cost: corrected.cost(),
                    edits: corrected.edits(),
                },
                tier: RankTier::CORRECTED,
            };
            let combined = field_cost
                .checked_add(corrected.cost())
                .ok_or(RankError::ScoreOverflow)?;
            consider_choice(&mut best, combined, choice, &field.id, value_index);
        }
    }

    for (representation_index, representation) in item.representations.iter().enumerate() {
        let origin = representation
            .origins
            .first()
            .ok_or(RankError::InconsistentTrace)?;
        let field_id = origin.field_id();
        let value_index = origin.value_index();
        let field_cost = profile.cost_for(field_id);
        let representation_cost = representation_cost(representation)?;
        let base_cost = field_cost
            .checked_add(representation_cost)
            .ok_or(RankError::ScoreOverflow)?;

        // A tagged romaji reading has its own conservative contract: raw
        // normalized exact/prefix, then optional bounded typing correction.
        // Running the general subsequence graph here would bypass the typo
        // budget by simply skipping arbitrary vowels or other characters.
        let reading_literal = if matches!(
            representation.kind,
            RepresentationKind::ReadingRomaji | RepresentationKind::GeneratedReadingRomaji
        ) {
            literal_reading_match(term, &representation.text, profile.costs())
                .map(ChoiceAlignment::ReadingLiteral)
        } else if representation.kind == RepresentationKind::ReadingMixedRomaji {
            literal_mixed_reading_match(term, &representation.text, profile.costs())
                .map(ChoiceAlignment::ReadingLiteral)
        } else {
            match_cancellable(
                scratch,
                &term.graph,
                &representation.text,
                profile.costs(),
                program.limits().max_dp_cells,
                term.match_kind,
                cancellation,
            )?
            .map(ChoiceAlignment::Graph)
        };
        if let Some(alignment) = reading_literal {
            let summary = match alignment {
                ChoiceAlignment::Graph(summary)
                | ChoiceAlignment::Joint(summary)
                | ChoiceAlignment::ReadingLiteral(summary) => summary,
                ChoiceAlignment::Typo { .. } => unreachable!("reading literal cannot be a typo"),
            };
            let tier = representation_rank_tier(representation.kind, summary);
            let choice = FieldChoice {
                target: ChoiceTarget::Representation {
                    representation_index,
                },
                alignment,
                tier,
            };
            let combined = base_cost
                .checked_add(alignment.cost())
                .ok_or(RankError::ScoreOverflow)?;
            consider_choice(&mut best, combined, choice, field_id, value_index);
            if matches!(
                representation.kind,
                RepresentationKind::ReadingRomaji | RepresentationKind::GeneratedReadingRomaji
            ) {
                // A valid unfinished prefix is a prediction, not a typo.
                continue;
            }
        }

        if eligible_joint_term(term, representation.kind)
            && let Some(joint) = &representation.joint
            && let Some(original) = item
                .fields
                .iter()
                .find(|field| &field.id == field_id)
                .and_then(|field| field.values.get(value_index))
            && pure_romanized_key_could_match(term, representation, original)
        {
            let alignment = match joint::match_cancellable(
                &mut scratch.joint,
                joint::JointAlignmentInput {
                    graph: &term.graph,
                    candidate: joint,
                    original,
                    reading: &representation.text,
                    romaji_key: matches!(
                        representation.kind,
                        RepresentationKind::ReadingRomaji | RepresentationKind::ReadingMixedRomaji
                    ),
                    costs: profile.costs(),
                    max_cells: program.limits().max_dp_cells,
                },
                cancellation,
            ) {
                Ok(alignment) => alignment,
                Err(limit @ AlignError::ResourceLimit { .. }) => {
                    joint_limit.get_or_insert(limit);
                    None
                }
                Err(other) => return Err(other.into()),
            };
            if let Some(alignment) = alignment {
                let choice = FieldChoice {
                    target: ChoiceTarget::Representation {
                        representation_index,
                    },
                    alignment: ChoiceAlignment::Joint(alignment),
                    tier: RankTier::GENERAL,
                };
                let combined = base_cost
                    .checked_add(alignment.cost)
                    .ok_or(RankError::ScoreOverflow)?;
                consider_choice(&mut best, combined, choice, field_id, value_index);
            }
        }

        if representation.kind != RepresentationKind::ReadingRomaji
            || term.match_kind != TermMatch::Fuzzy
        {
            continue;
        }
        let Some(config) = profile.romaji_typo_config() else {
            continue;
        };
        if !eligible_typo(term, representation, config) {
            continue;
        }
        let corrected = match_romaji_typo_cancellable(
            &term.original,
            representation.text.original(),
            config,
            || cancellation.is_cancelled(),
        );
        let Some(corrected) = (match corrected {
            Err(TypoError::Cancelled) => return Err(AlignError::Cancelled.into()),
            Err(other) => return Err(other.into()),
            Ok(result) => result,
        }) else {
            continue;
        };
        let tier = if corrected.edits() == 0 {
            RankTier::READING_EXACT
        } else {
            RankTier::CORRECTED
        };
        let choice = FieldChoice {
            target: ChoiceTarget::Representation {
                representation_index,
            },
            alignment: ChoiceAlignment::Typo {
                cost: corrected.cost(),
                edits: corrected.edits(),
            },
            tier,
        };
        let combined = base_cost
            .checked_add(corrected.cost())
            .ok_or(RankError::ScoreOverflow)?;
        consider_choice(&mut best, combined, choice, field_id, value_index);
    }

    if best.is_none()
        && let Some(limit) = joint_limit
    {
        return Err(limit.into());
    }
    Ok(best.map(|(cost, choice, _, _)| (cost, choice)))
}

fn eligible_joint_term(term: &TermProgram, kind: RepresentationKind) -> bool {
    if term.match_kind != TermMatch::Fuzzy {
        return false;
    }
    let mut has_han = false;
    let mut has_other_letter = false;
    let mut ascii_run = 0usize;
    let mut has_full_key_run = false;
    for ch in term.original.chars() {
        if is_han(ch) {
            has_han = true;
        } else if ch.is_alphabetic() {
            has_other_letter = true;
        }
        if ch.is_ascii_alphabetic() {
            ascii_run += 1;
            has_full_key_run |= ascii_run >= 3;
        } else {
            ascii_run = 0;
        }
    }
    has_han
        && if matches!(
            kind,
            RepresentationKind::ReadingRomaji | RepresentationKind::ReadingMixedRomaji
        ) {
            has_full_key_run
        } else {
            has_other_letter
        }
}

/// If the source is all Han and the derived key is all ASCII letters, every
/// ASCII letter in a mixed query must be consumed from that key in order.
/// Kana alternatives cannot match an all-ASCII key branch. Other source/key
/// shapes keep the full joint matcher instead of assuming this condition.
fn pure_romanized_key_could_match(
    term: &TermProgram,
    representation: &PreparedRepresentation,
    original: &PreparedText,
) -> bool {
    if !term.key_ascii_literal_only
        || representation.kind != RepresentationKind::ReadingRomaji
        || !original.original().chars().all(is_han)
        || !representation
            .text
            .original()
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic())
    {
        return true;
    }
    let mut input = term
        .original
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .map(|byte| byte.to_ascii_lowercase());
    let mut required = input.next();
    for byte in representation.text.original().bytes() {
        if required == Some(byte.to_ascii_lowercase()) {
            required = input.next();
        }
    }
    required.is_none()
}

fn literal_reading_match(
    term: &TermProgram,
    candidate: &PreparedText,
    costs: AlignmentCosts,
) -> Option<AlignmentSummary> {
    let query = term.normalized.as_bytes();
    let candidate_bytes = candidate.original().as_bytes();
    if query.is_empty()
        || !term
            .normalized
            .chars()
            .all(|character| character.is_ascii_alphabetic())
        || !candidate
            .original()
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic())
        || !candidate
            .chars()
            .iter()
            .all(|prepared| prepared.ch.is_ascii_alphabetic())
    {
        return None;
    }

    let mut positions = vec![(0usize, false)];
    for (query_position, &query_byte) in query.iter().enumerate() {
        let mut next = Vec::with_capacity(positions.len().saturating_mul(3));
        for &(candidate_position, used_variant) in &positions {
            if candidate_bytes
                .get(candidate_position)
                .is_none_or(|candidate_byte| !candidate_byte.eq_ignore_ascii_case(&query_byte))
            {
                continue;
            }
            let matched = candidate_position + 1;
            next.push((matched, used_variant));
            let extensions = omitted_long_vowel_extensions(
                term.normalized.as_ref(),
                query_position,
                query_position + 1,
                char::from(query_byte),
            );
            for &extension in extensions {
                if candidate_bytes.get(matched).is_some_and(|candidate_byte| {
                    candidate_byte.eq_ignore_ascii_case(&(extension as u8))
                }) {
                    next.push((matched + 1, true));
                }
            }
        }
        if next.is_empty() {
            return None;
        }
        next.sort_unstable();
        next.dedup();
        positions = next;
    }

    positions
        .into_iter()
        .map(|(candidate_position, used_variant)| {
            let quality = if candidate_position == candidate_bytes.len() {
                AlignmentQuality::Exact
            } else {
                AlignmentQuality::Prefix
            };
            let variant_cost = if used_variant {
                ReadingVariants::OMITTED_LONG_VOWEL_COST
            } else {
                0
            };
            AlignmentSummary {
                cost: variant_cost.saturating_add(if quality == AlignmentQuality::Exact {
                    0
                } else {
                    costs.prefix_interpretation
                }),
                interpretation: if used_variant {
                    InterpretationKind::Kana
                } else {
                    InterpretationKind::Literal
                },
                reason: if used_variant {
                    TransformationReason::LongVowel
                } else {
                    TransformationReason::Literal
                },
                quality,
            }
        })
        .min_by_key(|summary| {
            (
                u8::from(summary.quality != AlignmentQuality::Exact),
                summary.cost,
            )
        })
}

/// A mixed IME path can contain an unknown Han character. Preserve every
/// character in that span, and accept only an exact value or its prefix.
fn literal_mixed_reading_match(
    term: &TermProgram,
    candidate: &PreparedText,
    costs: AlignmentCosts,
) -> Option<AlignmentSummary> {
    let query_len = term.normalized.chars().count();
    if query_len == 0
        || query_len > candidate.chars().len()
        || !term
            .normalized
            .chars()
            .zip(candidate.chars().iter().map(|prepared| prepared.ch))
            .all(|(query, candidate)| query == candidate)
    {
        return None;
    }
    let quality = if query_len == candidate.chars().len() {
        AlignmentQuality::Exact
    } else {
        AlignmentQuality::Prefix
    };
    Some(AlignmentSummary {
        cost: if quality == AlignmentQuality::Exact {
            0
        } else {
            costs.prefix_interpretation
        },
        interpretation: InterpretationKind::Literal,
        reason: TransformationReason::Literal,
        quality,
    })
}

fn consider_choice(
    best: &mut Option<(u32, FieldChoice, FieldId, usize)>,
    combined: u32,
    choice: FieldChoice,
    field_id: &FieldId,
    value_index: usize,
) {
    let replace =
        best.as_ref()
            .is_none_or(|(current, current_choice, current_field, current_value)| {
                (
                    choice.tier,
                    combined,
                    field_id,
                    value_index,
                    choice.target.order_key(),
                ) < (
                    current_choice.tier,
                    *current,
                    current_field,
                    *current_value,
                    current_choice.target.order_key(),
                )
            });
    if replace {
        *best = Some((combined, choice, field_id.clone(), value_index));
    }
}

fn representation_cost(representation: &PreparedRepresentation) -> Result<u32, RankError> {
    // Confidence is bounded to 0..10000. A low-confidence provider reading may
    // remain reachable without silently outranking a trusted one at equal cost.
    representation
        .cost
        .checked_add(representation.confidence.ranking_penalty())
        .ok_or(RankError::ScoreOverflow)
}

fn eligible_typo(
    term: &TermProgram,
    representation: &PreparedRepresentation,
    config: TypoConfig,
) -> bool {
    eligible_ascii_typo_pair(
        term.original.as_bytes(),
        representation.text.original().as_bytes(),
        config,
        false,
    )
}

fn eligible_identifier_typo(
    term: &TermProgram,
    candidate: &PreparedText,
    config: TypoConfig,
) -> bool {
    term.match_kind == TermMatch::Fuzzy
        && eligible_ascii_typo_pair(
            term.original.as_bytes(),
            candidate.original().as_bytes(),
            config,
            true,
        )
}

fn eligible_ascii_typo_pair(
    query: &[u8],
    candidate: &[u8],
    config: TypoConfig,
    require_candidate_minimum: bool,
) -> bool {
    if query.len() < config.limits.min_query_chars
        || (require_candidate_minimum && candidate.len() < config.limits.min_query_chars)
        || query.len() > config.limits.max_query_chars
        || candidate.len() > config.limits.max_candidate_chars
        || !query.iter().all(u8::is_ascii_alphabetic)
        || !candidate.iter().all(u8::is_ascii_alphabetic)
        || query
            .len()
            .saturating_add(1)
            .saturating_mul(candidate.len().saturating_add(1))
            > config.limits.max_dp_cells
    {
        return false;
    }

    // Every ordinary operation changes length by at most one. The optional
    // romaji vowel-run operation may remove up to max_omitted_vowels in one
    // edit, so this remains a necessary bound for both profile routes.
    let max_length_per_edit = config.limits.max_omitted_vowels.max(1);
    if query.len().abs_diff(candidate.len())
        > usize::from(config.limits.max_edits).saturating_mul(max_length_per_edit)
    {
        return false;
    }

    // One insertion/deletion changes the letter histogram by one, a
    // substitution by two, and a transposition by zero. A vowel-run omission
    // changes at most max_omitted_vowels counts. Rejecting a larger L1
    // distance is therefore safe before allocating the OSA matrix.
    let max_histogram_delta = usize::from(config.limits.max_edits)
        .saturating_mul(config.limits.max_omitted_vowels.max(2));
    ascii_histogram_delta(query, candidate) <= max_histogram_delta
}

fn ascii_histogram_delta(left: &[u8], right: &[u8]) -> usize {
    let mut counts = [0i16; 26];
    for byte in left {
        counts[usize::from(byte.to_ascii_lowercase() - b'a')] += 1;
    }
    for byte in right {
        counts[usize::from(byte.to_ascii_lowercase() - b'a')] -= 1;
    }
    counts
        .into_iter()
        .map(|count| usize::from(count.unsigned_abs()))
        .sum()
}

fn rank_tier(
    term: &TermProgram,
    value: &crate::normalize::PreparedText,
    field: &FieldId,
    profile: &SearchProfile,
    allow_protected_tier: bool,
    alignment: AlignmentSummary,
) -> RankTier {
    if allow_protected_tier
        && profile.protects_original_exact(field)
        && term.original == value.original()
    {
        RankTier::ORIGINAL_EXACT
    } else if is_correction_reason(alignment.reason) {
        RankTier::CORRECTED
    } else if alignment.quality == AlignmentQuality::Boundary {
        RankTier::WORD
    } else if alignment.quality == AlignmentQuality::Prefix
        || alignment.interpretation == InterpretationKind::DictionaryPrefix
        || alignment.reason == TransformationReason::Prediction
    {
        RankTier::PREFIX
    } else if alignment.quality == AlignmentQuality::Exact {
        if alignment.interpretation == InterpretationKind::Literal {
            RankTier::NORMALIZED_EXACT
        } else {
            RankTier::READING_EXACT
        }
    } else {
        RankTier::GENERAL
    }
}

fn representation_rank_tier(kind: RepresentationKind, alignment: AlignmentSummary) -> RankTier {
    if matches!(
        kind,
        RepresentationKind::GeneratedReadingKana
            | RepresentationKind::GeneratedReadingRomaji
            | RepresentationKind::ReadingMixed
            | RepresentationKind::ReadingMixedRomaji
    ) {
        return RankTier::GENERAL;
    }
    if is_correction_reason(alignment.reason) {
        return RankTier::CORRECTED;
    }
    if alignment.quality == AlignmentQuality::Boundary {
        return RankTier::WORD;
    }
    if alignment.quality == AlignmentQuality::Prefix
        || alignment.interpretation == InterpretationKind::DictionaryPrefix
        || alignment.reason == TransformationReason::Prediction
    {
        return RankTier::PREFIX;
    }
    if alignment.quality == AlignmentQuality::Exact {
        if kind == RepresentationKind::Alias {
            RankTier::ALIAS_EXACT
        } else {
            RankTier::READING_EXACT
        }
    } else {
        RankTier::GENERAL
    }
}

fn is_correction_reason(reason: TransformationReason) -> bool {
    matches!(
        reason,
        TransformationReason::ConsonantAbbreviation | TransformationReason::Typo
    )
}

#[cfg(test)]
pub(crate) fn highlights(
    program: &QueryProgram,
    item: &PreparedItem,
    expected_score: Score,
    profile: &SearchProfile,
) -> Result<Vec<Highlight>, RankError> {
    trace_result(program, item, expected_score, profile).map(|traced| traced.highlights)
}

#[cfg(test)]
pub(crate) fn trace_result(
    program: &QueryProgram,
    item: &PreparedItem,
    expected_score: Score,
    profile: &SearchProfile,
) -> Result<TracedResult, RankError> {
    trace_result_cancellable(program, item, expected_score, profile, &NeverCancelled)
}

pub(crate) fn trace_result_cancellable<C: Cancellation>(
    program: &QueryProgram,
    item: &PreparedItem,
    expected_score: Score,
    profile: &SearchProfile,
    cancellation: &C,
) -> Result<TracedResult, RankError> {
    let mut grouped = BTreeMap::<(FieldId, usize), Vec<Range<usize>>>::new();
    let mut evidence = Vec::with_capacity(program.terms().len());
    let mut scratch = ScoreScratch::default();
    let mut total = 0u32;
    let single_term = program.terms().len() == 1;
    let mut score_tier = RankTier::ORIGINAL_EXACT;
    let mut bindings = BTreeSet::new();

    for term in program.terms() {
        if cancellation.is_cancelled() {
            return Err(AlignError::Cancelled.into());
        }
        let Some((term_cost, choice)) = best_field(
            &mut scratch,
            term,
            program,
            item,
            profile,
            single_term,
            cancellation,
        )?
        else {
            return Err(RankError::InconsistentTrace);
        };
        total = total
            .checked_add(term_cost)
            .ok_or(RankError::ScoreOverflow)?;

        if single_term {
            score_tier = choice.tier;
        } else {
            score_tier = score_tier.max(choice.tier);
        }
        let target = choice.target;
        let traced = trace_choice(term, program, item, profile, choice, cancellation)?;
        if !single_term {
            bindings.insert((traced.field_id.clone(), traced.value_index));
        }
        let ranges = grouped
            .entry((traced.field_id.clone(), traced.value_index))
            .or_default();
        ranges.extend(traced.ranges.iter().cloned());
        if program.highlights_all_occurrences() {
            ranges.extend(other_occurrences(
                term,
                program,
                item,
                profile,
                target,
                cancellation,
            )?);
        }
        let mut match_evidence = MatchEvidence::new(
            term.original.as_str(),
            term.source.clone(),
            traced.field_id,
            traced.value_index,
            traced.interpretation,
            traced.quality,
            traced.reasons,
            traced.ranges,
            traced.costs,
        );
        if let Some((kind, provider, confidence, steps)) = traced.representation {
            match_evidence = match_evidence.with_representation(kind, provider, confidence, steps);
        } else if !traced.typo_steps.is_empty() {
            match_evidence = match_evidence.with_typo_steps(traced.typo_steps);
        }
        evidence.push(match_evidence);
    }

    let (score_tier, total) =
        finish_and_aggregation(score_tier, total, &bindings, profile, single_term)?;

    if total != expected_score.cost() || score_tier != expected_score.tier() {
        return Err(RankError::InconsistentTrace);
    }

    let mut output = Vec::new();
    for ((field, value_index), mut ranges) in grouped {
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        let mut merged = Vec::<Range<usize>>::new();
        for range in ranges {
            if let Some(previous) = merged.last_mut()
                && range.start <= previous.end
            {
                previous.end = previous.end.max(range.end);
                continue;
            }
            merged.push(range);
        }
        output.extend(
            merged
                .into_iter()
                .map(|range| Highlight::new(field.clone(), value_index, range)),
        );
    }
    Ok(TracedResult {
        highlights: output,
        evidence,
    })
}

/// Bounds the occurrences one term highlights in one text, and the searches
/// spent finding them.
const MAX_OCCURRENCES: usize = 64;
const MAX_OCCURRENCE_SEARCHES: usize = 4 * MAX_OCCURRENCES;

/// The contiguous occurrences of TERM in the text its best match is in, as
/// source byte ranges of that field value: the text is searched again from
/// the end of each occurrence, as with the `g` flag of a regular expression.
/// A scattered alignment is not an occurrence; the search goes on after its
/// first character. The ranges may include the best match itself.
fn other_occurrences<C: Cancellation>(
    term: &TermProgram,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    target: ChoiceTarget,
    cancellation: &C,
) -> Result<Vec<Range<usize>>, RankError> {
    let (text, origins) = match target {
        ChoiceTarget::Original {
            field_index,
            value_index,
        } => (&item.fields[field_index].values[value_index], None),
        ChoiceTarget::Representation {
            representation_index,
        } => {
            let representation = &item.representations[representation_index];
            (
                &representation.text,
                Some(representation.origins.as_slice()),
            )
        }
    };
    let len = text.original().len();
    let mut found = Vec::new();
    let mut start = 0;
    let mut searches = 0;
    // Each round moves START forward by at least one character.
    while start < len && found.len() < MAX_OCCURRENCES && searches < MAX_OCCURRENCE_SEARCHES {
        searches += 1;
        if cancellation.is_cancelled() {
            return Err(AlignError::Cancelled.into());
        }
        let Some(rest) = text.view(start..len) else {
            // START splits a normalized character: try the next one.
            start += 1;
            while start < len && !text.original().is_char_boundary(start) {
                start += 1;
            }
            continue;
        };
        let Some(alignment) = trace_cancellable(
            &term.graph,
            &rest,
            profile.costs(),
            program.limits().max_dp_cells,
            term.match_kind,
            cancellation,
        )?
        else {
            break;
        };
        let ranges = highlight_ranges(&rest, &alignment.positions);
        let Some(first) = ranges.first() else {
            break;
        };
        if ranges.len() == 1 {
            found.push(start + first.start..start + first.end);
        }
        start += first.end.max(1);
        while start < len && !text.original().is_char_boundary(start) {
            start += 1;
        }
    }
    Ok(match origins {
        None => found,
        Some(origins) => map_representation_ranges(&found, origins),
    })
}

#[derive(Debug)]
struct ChoiceTrace {
    field_id: FieldId,
    value_index: usize,
    interpretation: InterpretationKind,
    quality: MatchQuality,
    reasons: Vec<TransformationReason>,
    ranges: Vec<Range<usize>>,
    costs: FeatureCosts,
    representation: Option<(
        RepresentationKind,
        crate::representation::ProviderIdentity,
        Confidence,
        Vec<crate::typo::TypoStep>,
    )>,
    typo_steps: Vec<crate::typo::TypoStep>,
}

fn trace_choice<C: Cancellation>(
    term: &TermProgram,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    choice: FieldChoice,
    cancellation: &C,
) -> Result<ChoiceTrace, RankError> {
    match choice.target {
        ChoiceTarget::Original {
            field_index,
            value_index,
        } => {
            let field = &item.fields[field_index];
            let value = &field.values[value_index];
            let (interpretation, quality, reasons, ranges, costs, typo_steps) =
                match choice.alignment {
                    ChoiceAlignment::Graph(expected) => {
                        let Some(alignment) = trace_cancellable(
                            &term.graph,
                            value,
                            profile.costs(),
                            program.limits().max_dp_cells,
                            term.match_kind,
                            cancellation,
                        )?
                        else {
                            return Err(RankError::InconsistentTrace);
                        };
                        if alignment.summary != expected {
                            return Err(RankError::InconsistentTrace);
                        }
                        (
                            alignment.summary.interpretation,
                            evidence_quality(choice.tier, alignment.summary.quality, None),
                            vec![alignment.summary.reason],
                            highlight_ranges(value, &alignment.positions),
                            FeatureCosts {
                                alignment: alignment.summary.cost,
                                field: profile.cost_for(&field.id),
                                ..FeatureCosts::default()
                            },
                            Vec::new(),
                        )
                    }
                    ChoiceAlignment::Typo { cost, edits } => {
                        let Some(config) = profile.identifier_typo_config(&field.id) else {
                            return Err(RankError::InconsistentTrace);
                        };
                        if !eligible_identifier_typo(term, value, config) {
                            return Err(RankError::InconsistentTrace);
                        }
                        let Some(corrected) = match_romaji_typo_cancellable(
                            &term.original,
                            value.original(),
                            config,
                            || cancellation.is_cancelled(),
                        )?
                        else {
                            return Err(RankError::InconsistentTrace);
                        };
                        if corrected.cost() != cost
                            || corrected.edits() != edits
                            || corrected.edits() == 0
                        {
                            return Err(RankError::InconsistentTrace);
                        }
                        let ranges = typo_ranges(&corrected);
                        if ranges.is_empty() {
                            return Err(RankError::InconsistentTrace);
                        }
                        (
                            InterpretationKind::Literal,
                            MatchQuality::Corrected,
                            vec![TransformationReason::Literal, TransformationReason::Typo],
                            ranges,
                            FeatureCosts {
                                field: profile.cost_for(&field.id),
                                typing: corrected.cost(),
                                ..FeatureCosts::default()
                            },
                            corrected.steps().to_vec(),
                        )
                    }
                    ChoiceAlignment::Joint(_) | ChoiceAlignment::ReadingLiteral(_) => {
                        return Err(RankError::InconsistentTrace);
                    }
                };
            Ok(ChoiceTrace {
                field_id: field.id.clone(),
                value_index,
                interpretation,
                quality,
                reasons,
                ranges,
                costs,
                representation: None,
                typo_steps,
            })
        }
        ChoiceTarget::Representation {
            representation_index,
        } => {
            let representation = &item.representations[representation_index];
            let origin = representation
                .origins
                .first()
                .ok_or(RankError::InconsistentTrace)?;
            let field_id = origin.field_id().clone();
            let value_index = origin.value_index();
            let representation_cost = representation_cost(representation)?;
            let (
                interpretation,
                quality,
                reasons,
                represented_ranges,
                alignment_cost,
                typing_cost,
                steps,
                source_ranges,
            ) = match choice.alignment {
                ChoiceAlignment::Graph(expected) => {
                    let Some(alignment) = trace_cancellable(
                        &term.graph,
                        &representation.text,
                        profile.costs(),
                        program.limits().max_dp_cells,
                        term.match_kind,
                        cancellation,
                    )?
                    else {
                        return Err(RankError::InconsistentTrace);
                    };
                    if alignment.summary != expected {
                        return Err(RankError::InconsistentTrace);
                    }
                    let reasons = vec![
                        alignment.summary.reason,
                        representation_reason(representation.kind),
                    ];
                    (
                        alignment.summary.interpretation,
                        evidence_quality(
                            choice.tier,
                            alignment.summary.quality,
                            Some(representation.kind),
                        ),
                        reasons,
                        highlight_ranges(&representation.text, &alignment.positions),
                        alignment.summary.cost,
                        0,
                        Vec::new(),
                        false,
                    )
                }
                ChoiceAlignment::Joint(expected) => {
                    let Some(joint) = &representation.joint else {
                        return Err(RankError::InconsistentTrace);
                    };
                    let Some(original) = item
                        .fields
                        .iter()
                        .find(|field| field.id == *origin.field_id())
                        .and_then(|field| field.values.get(value_index))
                    else {
                        return Err(RankError::InconsistentTrace);
                    };
                    let Some(alignment) = joint::trace_cancellable(
                        joint::JointAlignmentInput {
                            graph: &term.graph,
                            candidate: joint,
                            original,
                            reading: &representation.text,
                            romaji_key: matches!(
                                representation.kind,
                                RepresentationKind::ReadingRomaji
                                    | RepresentationKind::ReadingMixedRomaji
                            ),
                            costs: profile.costs(),
                            max_cells: program.limits().max_dp_cells,
                        },
                        cancellation,
                    )?
                    else {
                        return Err(RankError::InconsistentTrace);
                    };
                    if alignment.summary != expected {
                        return Err(RankError::InconsistentTrace);
                    }
                    (
                        alignment.summary.interpretation,
                        MatchQuality::MixedReading,
                        vec![
                            alignment.summary.reason,
                            representation_reason(representation.kind),
                        ],
                        alignment.ranges,
                        alignment.summary.cost,
                        0,
                        Vec::new(),
                        true,
                    )
                }
                ChoiceAlignment::ReadingLiteral(expected) => {
                    let Some(summary) =
                        (if representation.kind == RepresentationKind::ReadingMixedRomaji {
                            literal_mixed_reading_match(term, &representation.text, profile.costs())
                        } else {
                            literal_reading_match(term, &representation.text, profile.costs())
                        })
                    else {
                        return Err(RankError::InconsistentTrace);
                    };
                    if summary != expected {
                        return Err(RankError::InconsistentTrace);
                    }
                    let positions = (0..term.normalized.chars().count()).collect::<Vec<_>>();
                    (
                        InterpretationKind::Literal,
                        evidence_quality(choice.tier, summary.quality, Some(representation.kind)),
                        vec![
                            TransformationReason::Literal,
                            representation_reason(representation.kind),
                        ],
                        highlight_ranges(&representation.text, &positions),
                        summary.cost,
                        0,
                        Vec::new(),
                        false,
                    )
                }
                ChoiceAlignment::Typo { cost, edits } => {
                    let Some(config) = profile.romaji_typo_config() else {
                        return Err(RankError::InconsistentTrace);
                    };
                    let Some(corrected) = match_romaji_typo_cancellable(
                        &term.original,
                        representation.text.original(),
                        config,
                        || cancellation.is_cancelled(),
                    )?
                    else {
                        return Err(RankError::InconsistentTrace);
                    };
                    if corrected.cost() != cost || corrected.edits() != edits {
                        return Err(RankError::InconsistentTrace);
                    }
                    let represented_ranges = typo_ranges(&corrected);
                    let mut reasons = vec![
                        TransformationReason::Literal,
                        representation_reason(representation.kind),
                    ];
                    reasons.extend(typo_transformation_reasons(&corrected));
                    (
                        InterpretationKind::Literal,
                        if edits == 0 {
                            MatchQuality::ReadingExact
                        } else {
                            MatchQuality::Corrected
                        },
                        reasons,
                        represented_ranges,
                        0,
                        corrected.cost(),
                        corrected.steps().to_vec(),
                        false,
                    )
                }
            };
            let ranges = if source_ranges {
                represented_ranges
            } else {
                map_representation_ranges(&represented_ranges, &representation.origins)
            };
            if ranges.is_empty() {
                return Err(RankError::InconsistentTrace);
            }
            Ok(ChoiceTrace {
                field_id: field_id.clone(),
                value_index,
                interpretation,
                quality,
                reasons,
                ranges,
                costs: FeatureCosts {
                    alignment: alignment_cost,
                    field: profile.cost_for(&field_id),
                    representation: representation_cost,
                    typing: typing_cost,
                },
                representation: Some((
                    representation.kind,
                    representation.provider.clone(),
                    representation.confidence,
                    steps,
                )),
                typo_steps: Vec::new(),
            })
        }
    }
}

fn typo_ranges(corrected: &TypoMatch) -> Vec<Range<usize>> {
    corrected
        .steps()
        .iter()
        .filter(|step| step.candidate_range.start < step.candidate_range.end)
        .map(|step| step.candidate_range.clone())
        .collect()
}

fn typo_transformation_reasons(corrected: &TypoMatch) -> Vec<TransformationReason> {
    let mut consonant_abbreviation = false;
    let mut ordinary_typo = false;
    for step in corrected.steps() {
        match step.operation {
            crate::typo::TypoOperation::Exact => {}
            crate::typo::TypoOperation::InternalVowelRunOmission => {
                consonant_abbreviation = true;
            }
            _ => ordinary_typo = true,
        }
    }
    let mut reasons = Vec::with_capacity(2);
    if consonant_abbreviation {
        reasons.push(TransformationReason::ConsonantAbbreviation);
    }
    if ordinary_typo {
        reasons.push(TransformationReason::Typo);
    }
    reasons
}

fn map_representation_ranges(
    represented_ranges: &[Range<usize>],
    origins: &[OriginSpan],
) -> Vec<Range<usize>> {
    let mut original = Vec::new();
    for represented in represented_ranges {
        for origin in origins {
            let derived = origin.representation_byte_range();
            if represented.start < derived.end && derived.start < represented.end {
                original.push(origin.source_byte_range().clone());
            }
        }
    }
    original.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged = Vec::<Range<usize>>::new();
    for range in original {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

fn evidence_quality(
    tier: RankTier,
    quality: AlignmentQuality,
    representation: Option<RepresentationKind>,
) -> MatchQuality {
    if matches!(
        representation,
        Some(RepresentationKind::GeneratedReadingKana | RepresentationKind::GeneratedReadingRomaji)
    ) {
        return MatchQuality::GeneratedReading;
    }
    if tier == RankTier::ORIGINAL_EXACT {
        return MatchQuality::OriginalExact;
    }
    if tier == RankTier::READING_EXACT {
        return MatchQuality::ReadingExact;
    }
    if tier == RankTier::ALIAS_EXACT {
        return MatchQuality::AliasExact;
    }
    if tier == RankTier::WORD {
        return MatchQuality::Word;
    }
    if tier == RankTier::PREFIX {
        return MatchQuality::Prefix;
    }
    if tier == RankTier::CORRECTED {
        return MatchQuality::Corrected;
    }
    if quality == AlignmentQuality::Exact
        && matches!(
            representation,
            Some(RepresentationKind::ReadingMixed | RepresentationKind::ReadingMixedRomaji)
        )
    {
        return MatchQuality::MixedReading;
    }
    match quality {
        AlignmentQuality::Exact => MatchQuality::NormalizedExact,
        AlignmentQuality::Boundary => MatchQuality::Word,
        AlignmentQuality::Prefix => MatchQuality::Prefix,
        AlignmentQuality::Contiguous => MatchQuality::Contiguous,
        AlignmentQuality::Subsequence => MatchQuality::Subsequence,
    }
}

fn representation_reason(kind: RepresentationKind) -> TransformationReason {
    match kind {
        RepresentationKind::ReadingKana
        | RepresentationKind::ReadingRomaji
        | RepresentationKind::ReadingMixed
        | RepresentationKind::ReadingMixedRomaji => TransformationReason::Reading,
        RepresentationKind::GeneratedReadingKana | RepresentationKind::GeneratedReadingRomaji => {
            TransformationReason::GeneratedReading
        }
        RepresentationKind::Alias => TransformationReason::Alias,
        RepresentationKind::Typing => TransformationReason::Typing,
    }
}

#[cfg(test)]
mod tests {
    use crate::japanese::StaticExpander;
    use crate::model::{
        AndAggregation, Batch, InterpretationKind, Item, MatchQuality, Normalization, SourceId,
        TransformationReason,
    };
    use crate::query::QueryCompiler;
    use crate::representation::{
        Confidence, OriginSpan, ProviderIdentity, RepresentationInput, RepresentationKind,
    };
    use crate::store::Store;
    use crate::typo::{TypoConfig, TypoOperation, match_romaji_typo};

    use super::*;

    #[test]
    fn and_scoring_order_matches_input_order_and_keeps_input_evidence_order() {
        let program = QueryCompiler::literal_only()
            .compile("common needlemark")
            .expect("compile");
        assert_eq!(program.scoring_order(), [1, 0]);

        let source = SourceId::new("and-order");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("both").field("stem", "common needlemark"))
                    .upsert(Item::new("common-only").field("stem", "common unrelated"))
                    .upsert(Item::new("rare-only").field("stem", "needlemark"))
                    .upsert(
                        Item::new("split")
                            .field("stem", "common")
                            .field("parent", "needlemark"),
                    ),
                Normalization::default(),
            )
            .expect("items");
        let profile = SearchProfile::default();
        for key in ["both", "common-only", "rare-only", "split"] {
            let item = store
                .get(&crate::model::ItemId::new(source.clone(), key))
                .expect("item");
            let reordered = score_item(&mut ScoreScratch::default(), &program, item, &profile);
            let input_order =
                score_item_input_order(&mut ScoreScratch::default(), &program, item, &profile);
            assert_eq!(reordered, input_order, "candidate {key}");
            if let Some(score) = reordered.expect("score") {
                let evidence = trace_result(&program, item, score, &profile).expect("trace");
                assert_eq!(evidence.evidence.len(), 2);
                assert_eq!(evidence.evidence[0].query_range(), &(0..6));
                assert_eq!(evidence.evidence[1].query_range(), &(7..17));
            }
        }
    }

    #[test]
    #[ignore = "manual release-only AND scoring order comparison"]
    fn and_scoring_order_release_probe() {
        let iterations = std::env::var("KASANE_AND_ORDER_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(250_000);
        let program = QueryCompiler::literal_only()
            .compile("common needlemark")
            .expect("compile");
        let source = SourceId::new("and-order-probe");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("candidate").field("stem", "common but otherwise unrelated material"),
                ),
                Normalization::default(),
            )
            .expect("item");
        let item = store
            .get(&crate::model::ItemId::new(source, "candidate"))
            .expect("item");
        let profile = SearchProfile::default();

        let mut reordered_scratch = ScoreScratch::default();
        let reordered_started = std::time::Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                score_item(&mut reordered_scratch, &program, item, &profile)
                    .expect("reordered score"),
            );
        }
        let reordered_ns = reordered_started.elapsed().as_nanos();

        let mut input_scratch = ScoreScratch::default();
        let input_started = std::time::Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                score_item_input_order(&mut input_scratch, &program, item, &profile)
                    .expect("input-order score"),
            );
        }
        let input_ns = input_started.elapsed().as_nanos();
        println!(
            "iterations={iterations} reordered_total_ns={reordered_ns} input_total_ns={input_ns} reordered_ns_per_call={} input_ns_per_call={}",
            reordered_ns / iterations as u128,
            input_ns / iterations as u128,
        );
    }

    #[test]
    fn terms_may_match_different_fields_with_a_bounded_cohesion_cost() {
        let expander =
            StaticExpander::new().with("kensaku", "検索", InterpretationKind::DictionaryExact);
        let program = QueryCompiler::new(expander)
            .compile("kensaku md")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    crate::model::Item::new("one")
                        .field("title", "検索メモ")
                        .field_values("keywords", ["md", "markdown docs"]),
                ),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "one"))
            .expect("item");
        let profile = SearchProfile::default();
        let mut scratch = ScoreScratch::default();
        let score = score_item(&mut scratch, &program, item, &profile)
            .expect("score")
            .expect("match");
        assert_eq!(score.cost(), 12);
        assert_eq!(
            highlights(&program, item, score, &profile)
                .expect("highlights")
                .len(),
            2
        );
    }

    #[test]
    fn and_aggregation_uses_worst_tier_and_bounded_value_cohesion() {
        let program = QueryCompiler::literal_only()
            .compile("alpha beta")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("dense").field("stem", "alpha beta"))
                    .upsert(
                        Item::new("split-prefix")
                            .field("stem", "alpha x")
                            .field("parent", "beta x"),
                    )
                    .upsert(
                        Item::new("split-exact")
                            .field("stem", "alpha")
                            .field("parent", "beta"),
                    ),
                Normalization::default(),
            )
            .expect("items");
        let legacy = SearchProfile::default().and_aggregation(AndAggregation::Sum);
        let cohesive = SearchProfile::default().and_aggregation(AndAggregation::WorstTier {
            value_switch_cost: 12,
        });
        let mut scratch = ScoreScratch::default();
        let score = |scratch: &mut ScoreScratch, key: &str, profile: &SearchProfile| {
            score_item(
                scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                profile,
            )
            .expect("score")
            .expect("match")
        };

        let legacy_dense = score(&mut scratch, "dense", &legacy);
        let legacy_split = score(&mut scratch, "split-prefix", &legacy);
        assert!(legacy_split < legacy_dense);
        assert_eq!(legacy_dense.tier(), RankTier::GENERAL);

        let cohesive_dense = score(&mut scratch, "dense", &cohesive);
        let cohesive_split = score(&mut scratch, "split-prefix", &cohesive);
        assert!(cohesive_dense < cohesive_split);
        assert_eq!(cohesive_split.cost() - legacy_split.cost(), 12);

        let legacy_exact = score(&mut scratch, "split-exact", &legacy);
        let cohesive_exact = score(&mut scratch, "split-exact", &cohesive);
        assert_eq!(legacy_exact.tier(), RankTier::GENERAL);
        assert_eq!(cohesive_exact.tier(), RankTier::NORMALIZED_EXACT);
        assert_eq!(cohesive_exact.cost(), 12);
        assert_eq!(
            trace_result(
                &program,
                store
                    .get(&crate::model::ItemId::new(source, "split-exact"))
                    .expect("item"),
                cohesive_exact,
                &cohesive
            )
            .expect("trace")
            .evidence
            .len(),
            2
        );
    }

    #[test]
    fn interpretation_length_does_not_bias_exact_matches() {
        let expander = StaticExpander::new()
            .with("kensaku", "けんさく", InterpretationKind::Kana)
            .with("kensaku", "検索", InterpretationKind::DictionaryExact);
        let program = QueryCompiler::new(expander)
            .compile("kensaku")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(crate::model::Item::new("roman").field("title", "kensaku"))
                    .upsert(crate::model::Item::new("kana").field("title", "けんさく"))
                    .upsert(crate::model::Item::new("kanji").field("title", "検索")),
                Normalization::default(),
            )
            .expect("upsert");
        let mut scratch = ScoreScratch::default();
        let scores = ["roman", "kana", "kanji"].map(|key| {
            score_item(
                &mut scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                &SearchProfile::default(),
            )
            .expect("score")
            .expect("match")
            .cost()
        });
        assert_eq!(scores, [0, 0, 0]);
    }

    #[test]
    fn prefix_interpretation_has_an_explicit_cost() {
        let exact = QueryCompiler::new(StaticExpander::new().with(
            "kensak",
            "検索",
            InterpretationKind::DictionaryExact,
        ))
        .compile("kensak")
        .expect("exact");
        let prefix = QueryCompiler::new(StaticExpander::new().with(
            "kensak",
            "検索",
            InterpretationKind::DictionaryPrefix,
        ))
        .compile("kensak")
        .expect("prefix");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(crate::model::Item::new("item").field("title", "検索")),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "item"))
            .expect("item");
        let mut scratch = ScoreScratch::default();
        let exact = score_item(&mut scratch, &exact, item, &SearchProfile::default())
            .expect("score")
            .expect("match");
        let prefix = score_item(&mut scratch, &prefix, item, &SearchProfile::default())
            .expect("score")
            .expect("match");
        assert!(exact < prefix);
        assert_eq!(prefix.tier(), RankTier::PREFIX);
        let traced = trace_result(
            &QueryCompiler::new(StaticExpander::new().with(
                "kensak",
                "検索",
                InterpretationKind::DictionaryPrefix,
            ))
            .compile("kensak")
            .expect("prefix trace program"),
            item,
            prefix,
            &SearchProfile::default(),
        )
        .expect("prefix trace");
        assert_eq!(traced.evidence[0].quality(), MatchQuality::Prefix);
    }

    #[test]
    fn highlight_maps_back_to_original_grapheme_bytes() {
        let program = QueryCompiler::literal_only().compile("é").expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(crate::model::Item::new("item").field("title", "e\u{301}")),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "item"))
            .expect("item");
        let mut scratch = ScoreScratch::default();
        let score = score_item(&mut scratch, &program, item, &SearchProfile::default())
            .expect("score")
            .expect("match");
        let highlights =
            highlights(&program, item, score, &SearchProfile::default()).expect("highlight");
        assert_eq!(highlights[0].byte_range(), &(0..3));
    }

    fn provider() -> ProviderIdentity {
        ProviderIdentity::new("test-reading", "v1", 1).expect("provider")
    }

    fn whole_word_reading(original: &str, reading: &str) -> RepresentationInput {
        RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            reading,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..original.len(),
                0..reading.len(),
            )],
            provider(),
            Confidence::CERTAIN,
            0,
        )
    }

    #[test]
    fn exact_tiers_keep_original_and_normalized_names_ahead_of_readings() {
        let program = QueryCompiler::literal_only()
            .compile_single("shoukakinaika")
            .expect("compile");
        let original = "消化器内科";
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("raw").field("stem", "shoukakinaika"))
                    .upsert(Item::new("normalized").field("stem", "SHOUKAKINAIKA"))
                    .upsert(
                        Item::new("reading")
                            .field("stem", original)
                            .representation(whole_word_reading(original, "shoukakinaika")),
                    ),
                Normalization::default(),
            )
            .expect("upsert");
        let profile = SearchProfile::default().protect_original_exact("stem");
        let mut scratch = ScoreScratch::default();
        let scores = ["raw", "normalized", "reading"].map(|key| {
            score_item(
                &mut scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                &profile,
            )
            .expect("score")
            .expect("match")
        });
        assert_eq!(
            scores.map(Score::tier),
            [
                RankTier::ORIGINAL_EXACT,
                RankTier::NORMALIZED_EXACT,
                RankTier::READING_EXACT,
            ]
        );
        assert!(scores[0] < scores[1] && scores[1] < scores[2]);
        let reading = store
            .get(&crate::model::ItemId::new(source, "reading"))
            .expect("item");
        let traced = trace_result(&program, reading, scores[2], &profile).expect("trace");
        assert_eq!(traced.highlights[0].byte_range(), &(0..original.len()));
        assert_eq!(traced.evidence[0].quality(), MatchQuality::ReadingExact);
        assert_eq!(traced.evidence[0].provider(), Some(&provider()));
    }

    #[test]
    fn rank_tiers_keep_prefixes_ahead_of_corrections_and_general_fuzzy_matches() {
        let program = QueryCompiler::literal_only()
            .compile_single("tamitti")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("word").field("stem", "notes tamitti files"))
                    .upsert(Item::new("prefix").field("stem", "tamitti-notes"))
                    .upsert(
                        Item::new("corrected")
                            .field("stem", "田美都")
                            .representation(whole_word_reading("田美都", "tamitto")),
                    )
                    .upsert(Item::new("general").field("stem", "t-a-m-i-t-t-i")),
                Normalization::default(),
            )
            .expect("items");
        let profile = SearchProfile::default().romaji_typo(TypoConfig::default());
        let mut scratch = ScoreScratch::default();
        let scores = ["word", "prefix", "corrected", "general"].map(|key| {
            score_item(
                &mut scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                &profile,
            )
            .expect("score")
            .expect("match")
        });
        assert_eq!(
            scores.map(Score::tier),
            [
                RankTier::WORD,
                RankTier::PREFIX,
                RankTier::CORRECTED,
                RankTier::GENERAL,
            ]
        );
        assert!(scores.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn bounded_romaji_typo_finds_vowel_omission_and_traces_original_word() {
        let original = "消化器内科";
        let program = QueryCompiler::literal_only()
            .compile_single("shkakinaika")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("medical")
                        .field("stem", original)
                        .representation(whole_word_reading(original, "shoukakinaika")),
                ),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "medical"))
            .expect("item");
        let profile = SearchProfile::default().romaji_typo(TypoConfig::default());
        let mut scratch = ScoreScratch::default();
        let score = score_item(&mut scratch, &program, item, &profile)
            .expect("score")
            .expect("match");
        let traced = trace_result(&program, item, score, &profile).expect("trace");
        assert_eq!(traced.highlights[0].byte_range(), &(0..original.len()));
        assert_eq!(traced.evidence[0].quality(), MatchQuality::Corrected);
        assert_eq!(traced.evidence[0].costs().typing, 3);
        assert_eq!(traced.evidence[0].provider(), Some(&provider()));
        assert_eq!(
            traced.evidence[0]
                .reasons()
                .iter()
                .map(|reason| format!("{reason:?}"))
                .collect::<Vec<_>>(),
            ["Literal", "Reading", "ConsonantAbbreviation"]
        );
        assert!(
            traced.evidence[0]
                .typo_steps()
                .iter()
                .any(|step| { step.operation == TypoOperation::InternalVowelRunOmission })
        );
    }

    #[test]
    fn ordinary_missing_character_remains_a_typo_reason() {
        let corrected = match_romaji_typo("shoukakinaik", "shoukakinaika", TypoConfig::default())
            .expect("bounded typo")
            .expect("missing character match");
        assert!(
            corrected
                .steps()
                .iter()
                .any(|step| step.operation == TypoOperation::Deletion)
        );
        assert_eq!(
            typo_transformation_reasons(&corrected),
            [TransformationReason::Typo]
        );
    }

    #[test]
    fn identifier_typo_is_field_scoped_bounded_and_traced_on_the_original() {
        let program = QueryCompiler::literal_only()
            .compile_single("docuemnt")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("corrected").field("stem", "document"))
                    .upsert(Item::new("exact").field("stem", "docuemnt"))
                    .upsert(Item::new("wrong-field").field("path", "document")),
                Normalization::default(),
            )
            .expect("upsert");
        let mut config = TypoConfig::default();
        config.limits.max_edits = 1;
        config.limits.max_cost = 5;
        config.limits.max_omitted_vowels = 0;
        let profile = SearchProfile::default()
            .protect_original_exact("stem")
            .identifier_typo_field("stem", config);
        let mut scratch = ScoreScratch::default();
        let corrected = store
            .get(&crate::model::ItemId::new(source.clone(), "corrected"))
            .expect("corrected");
        let corrected_score = score_item(&mut scratch, &program, corrected, &profile)
            .expect("score")
            .expect("corrected match");
        let exact_score = score_item(
            &mut scratch,
            &program,
            store
                .get(&crate::model::ItemId::new(source.clone(), "exact"))
                .expect("exact"),
            &profile,
        )
        .expect("score")
        .expect("exact match");
        assert_eq!(exact_score.tier(), RankTier::ORIGINAL_EXACT);
        assert_eq!(corrected_score.tier(), RankTier::CORRECTED);
        assert!(exact_score < corrected_score);
        assert!(
            score_item(
                &mut scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), "wrong-field"))
                    .expect("wrong field"),
                &profile,
            )
            .expect("score")
            .is_none()
        );

        let traced = trace_result(&program, corrected, corrected_score, &profile).expect("trace");
        assert_eq!(traced.highlights[0].byte_range(), &(0.."document".len()));
        assert_eq!(traced.evidence[0].quality(), MatchQuality::Corrected);
        assert_eq!(traced.evidence[0].provider(), None);
        assert_eq!(traced.evidence[0].representation_kind(), None);
        assert_eq!(traced.evidence[0].costs().typing, 3);
        assert!(
            traced.evidence[0]
                .reasons()
                .contains(&TransformationReason::Typo)
        );
        assert!(
            traced.evidence[0]
                .typo_steps()
                .iter()
                .any(|step| step.operation == TypoOperation::AdjacentTransposition)
        );

        for (query, candidate) in [
            ("readne", "readme"),
            ("readmee", "readme"),
            ("v1.3", "v1.2"),
        ] {
            let guarded = QueryCompiler::literal_only()
                .compile_single(query)
                .expect("guarded compile");
            let mut guarded_store = Store::default();
            let guarded_source = SourceId::new(format!("guarded-{query}"));
            let guarded_epoch = guarded_store
                .create_source(guarded_source.clone())
                .expect("guarded source");
            guarded_store
                .apply_batch(
                    &guarded_source,
                    guarded_epoch,
                    None,
                    Batch::new().upsert(Item::new("candidate").field("stem", candidate)),
                    Normalization::default(),
                )
                .expect("guarded upsert");
            assert!(
                score_item(
                    &mut scratch,
                    &guarded,
                    guarded_store
                        .get(&crate::model::ItemId::new(guarded_source, "candidate"))
                        .expect("guarded candidate"),
                    &profile,
                )
                .expect("guarded score")
                .is_none(),
                "{query:?} must not correct to {candidate:?}"
            );
        }
    }

    #[test]
    fn ascii_typo_prefilter_never_rejects_an_accepted_small_alignment() {
        fn words(alphabet: &[u8], max_len: usize) -> Vec<String> {
            fn extend(output: &mut Vec<String>, prefix: &mut String, alphabet: &[u8], left: usize) {
                if !prefix.is_empty() {
                    output.push(prefix.clone());
                }
                if left == 0 {
                    return;
                }
                for byte in alphabet {
                    prefix.push(char::from(*byte));
                    extend(output, prefix, alphabet, left - 1);
                    prefix.pop();
                }
            }
            let mut output = Vec::new();
            extend(&mut output, &mut String::new(), alphabet, max_len);
            output
        }

        let mut config = TypoConfig::default();
        config.limits.min_query_chars = 1;
        config.limits.max_query_chars = 4;
        config.limits.max_candidate_chars = 4;
        config.limits.max_edits = 2;
        config.limits.max_cost = 12;
        config.limits.max_dp_cells = 25;
        config.limits.max_omitted_vowels = 2;
        let words = words(b"abe", 4);
        for query in &words {
            for candidate in &words {
                if match_romaji_typo(query, candidate, config)
                    .expect("small alignment")
                    .is_some()
                {
                    assert!(
                        eligible_ascii_typo_pair(
                            query.as_bytes(),
                            candidate.as_bytes(),
                            config,
                            false,
                        ),
                        "prefilter rejected {query:?} -> {candidate:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn alias_alignment_maps_only_the_matching_part_to_source() {
        let original = "消化器内科";
        let field = FieldId::new("stem");
        let alias = RepresentationInput::new(
            RepresentationKind::Alias,
            "digestcare",
            vec![
                OriginSpan::new(field.clone(), 0, 0..9, 0..6),
                OriginSpan::new(field.clone(), 0, 9..original.len(), 6..10),
            ],
            provider(),
            Confidence::CERTAIN,
            0,
        );
        let program = QueryCompiler::literal_only()
            .compile_single("care")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("medical")
                        .field("stem", original)
                        .representation(alias),
                ),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "medical"))
            .expect("item");
        let profile = SearchProfile::default();
        let mut scratch = ScoreScratch::default();
        let score = score_item(&mut scratch, &program, item, &profile)
            .expect("score")
            .expect("match");
        let traced = trace_result(&program, item, score, &profile).expect("trace");
        assert_eq!(traced.highlights.len(), 1);
        assert_eq!(traced.highlights[0].byte_range(), &(9..original.len()));
        assert_eq!(
            traced.evidence[0].representation_kind(),
            Some(RepresentationKind::Alias)
        );
        assert!(traced.evidence[0].typo_steps().is_empty());
    }

    #[test]
    fn exact_alias_has_its_own_tier_and_uses_provider_confidence() {
        let original = "電子計算機";
        let field = FieldId::new("stem");
        let identity =
            ProviderIdentity::new("curated-alias", "fixture-1", 1).expect("provider identity");
        let alias = |confidence| {
            RepresentationInput::new(
                RepresentationKind::Alias,
                "コンピュータ",
                vec![OriginSpan::new(
                    field.clone(),
                    0,
                    0..original.len(),
                    0.."コンピュータ".len(),
                )],
                identity.clone(),
                confidence,
                4,
            )
        };
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        let certain = Confidence::CERTAIN;
        let uncertain = Confidence::from_percent(40).expect("confidence");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(
                        Item::new("z-certain")
                            .field("stem", original)
                            .representation(alias(certain)),
                    )
                    .upsert(
                        Item::new("a-uncertain")
                            .field("stem", original)
                            .representation(alias(uncertain)),
                    ),
                Normalization::default(),
            )
            .expect("aliases");
        let program = QueryCompiler::literal_only()
            .compile_single("コンピュータ")
            .expect("query");
        let profile = SearchProfile::default();
        let mut scratch = ScoreScratch::default();
        let score = |scratch: &mut ScoreScratch, key: &str| {
            score_item(
                scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                &profile,
            )
            .expect("score")
            .expect("match")
        };
        let certain_score = score(&mut scratch, "z-certain");
        let uncertain_score = score(&mut scratch, "a-uncertain");
        assert_eq!(certain_score.tier(), RankTier::ALIAS_EXACT);
        assert_eq!(uncertain_score.tier(), RankTier::ALIAS_EXACT);
        assert!(certain_score < uncertain_score);

        let item = store
            .get(&crate::model::ItemId::new(source, "z-certain"))
            .expect("item");
        let traced = trace_result(&program, item, certain_score, &profile).expect("trace");
        assert_eq!(traced.evidence[0].quality(), MatchQuality::AliasExact);
        assert_eq!(
            traced.evidence[0].representation_confidence(),
            Some(certain)
        );
        assert_eq!(traced.evidence[0].provider(), Some(&identity));
    }

    #[test]
    fn generated_reading_stays_below_verified_reading_and_is_explicit() {
        let original = "未知語";
        let field = FieldId::new("stem");
        let generated_provider =
            ProviderIdentity::new("reading-model", "fixture-1", 1).expect("provider identity");
        let reading = |kind, provider, confidence, cost| {
            RepresentationInput::new(
                kind,
                "michigo",
                vec![OriginSpan::new(
                    field.clone(),
                    0,
                    0..original.len(),
                    0.."michigo".len(),
                )],
                provider,
                confidence,
                cost,
            )
        };
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(
                        Item::new("a-generated")
                            .field("stem", original)
                            .representation(reading(
                                RepresentationKind::GeneratedReadingRomaji,
                                generated_provider.clone(),
                                Confidence::from_percent(40).expect("confidence"),
                                20,
                            )),
                    )
                    .upsert(
                        Item::new("z-verified")
                            .field("stem", original)
                            .representation(reading(
                                RepresentationKind::ReadingRomaji,
                                provider(),
                                Confidence::CERTAIN,
                                0,
                            )),
                    ),
                Normalization::default(),
            )
            .expect("readings");
        let program = QueryCompiler::literal_only()
            .compile_single("michigo")
            .expect("query");
        let profile = SearchProfile::default();
        let mut scratch = ScoreScratch::default();
        let score = |scratch: &mut ScoreScratch, key: &str| {
            score_item(
                scratch,
                &program,
                store
                    .get(&crate::model::ItemId::new(source.clone(), key))
                    .expect("item"),
                &profile,
            )
            .expect("score")
            .expect("match")
        };
        let generated_score = score(&mut scratch, "a-generated");
        let verified_score = score(&mut scratch, "z-verified");
        assert_eq!(generated_score.tier(), RankTier::GENERAL);
        assert_eq!(verified_score.tier(), RankTier::READING_EXACT);
        assert!(verified_score < generated_score);

        let generated = store
            .get(&crate::model::ItemId::new(source, "a-generated"))
            .expect("item");
        let traced = trace_result(&program, generated, generated_score, &profile).expect("trace");
        assert_eq!(traced.evidence[0].quality(), MatchQuality::GeneratedReading);
        assert_eq!(
            traced.evidence[0].representation_kind(),
            Some(RepresentationKind::GeneratedReadingRomaji)
        );
        assert_eq!(
            traced.evidence[0].representation_confidence(),
            Some(Confidence::from_percent(40).expect("confidence"))
        );
        assert_eq!(traced.evidence[0].provider(), Some(&generated_provider));
        assert!(
            traced.evidence[0]
                .reasons()
                .contains(&TransformationReason::GeneratedReading)
        );
        assert!(traced.evidence[0].typo_steps().is_empty());
    }

    #[test]
    fn short_and_protected_terms_never_receive_typo_steps() {
        let original = "消化器内科";
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("medical")
                        .field("stem", original)
                        .representation(whole_word_reading(original, "shoukakinaika")),
                ),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "medical"))
            .expect("item");
        let profile = SearchProfile::default().romaji_typo(TypoConfig::default());
        for query in ["shk", "shk1", "shk+"] {
            let program = QueryCompiler::literal_only()
                .compile_single(query)
                .expect("compile");
            let mut scratch = ScoreScratch::default();
            assert_eq!(
                score_item(&mut scratch, &program, item, &profile).expect("score"),
                None,
                "query {query} must not bypass its short-input or protected-span guard"
            );
        }
        let program = QueryCompiler::literal_only()
            .compile_single("shkakinaika")
            .expect("compile");
        assert_eq!(
            score_item(
                &mut ScoreScratch::default(),
                &program,
                item,
                &SearchProfile::default()
            )
            .expect("score"),
            None,
            "general subsequence alignment must not bypass disabled typo correction"
        );
    }

    #[test]
    fn unfinished_romaji_prefix_uses_prediction_without_typo() {
        let original = "消化器内科";
        let program = QueryCompiler::literal_only()
            .compile_single("shoukaki")
            .expect("compile");
        let source = SourceId::new("fixture");
        let mut store = Store::default();
        let epoch = store.create_source(source.clone()).expect("source");
        store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(
                    Item::new("medical")
                        .field("stem", original)
                        .representation(whole_word_reading(original, "shoukakinaika")),
                ),
                Normalization::default(),
            )
            .expect("upsert");
        let item = store
            .get(&crate::model::ItemId::new(source, "medical"))
            .expect("item");
        let profile = SearchProfile::default().romaji_typo(TypoConfig::default());
        let score = score_item(&mut ScoreScratch::default(), &program, item, &profile)
            .expect("score")
            .expect("prefix match");
        assert_eq!(score.tier(), RankTier::PREFIX);
        assert_eq!(score.cost(), profile.costs().prefix_interpretation);
        let traced = trace_result(&program, item, score, &profile).expect("trace");
        assert_eq!(traced.evidence[0].quality(), MatchQuality::Prefix);
        assert_eq!(traced.evidence[0].costs().typing, 0);
        assert!(traced.evidence[0].typo_steps().is_empty());
    }
}
