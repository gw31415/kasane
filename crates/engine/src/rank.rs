use std::collections::BTreeMap;
use std::ops::Range;

use thiserror::Error;

use crate::align::{
    AlignError, Cancellation, NeverCancelled, ScoreScratch, score_cancellable, trace,
};
use crate::model::{FieldId, Highlight, Score, SearchProfile};
use crate::normalize::highlight_ranges;
use crate::query::{QueryGraph, QueryProgram};
use crate::store::PreparedItem;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub(crate) enum RankError {
    #[error(transparent)]
    Alignment(#[from] AlignError),
    #[error("score overflow")]
    ScoreOverflow,
    #[error("the winning alignment no longer matches its score")]
    InconsistentTrace,
}

#[derive(Debug, Clone, Copy)]
struct FieldChoice {
    field_index: usize,
    value_index: usize,
    alignment_cost: u32,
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
    let mut total = 0u32;
    for term in program.terms() {
        if cancellation.is_cancelled() {
            return Err(AlignError::Cancelled.into());
        }
        let Some((term_cost, _)) =
            best_field(scratch, &term.graph, program, item, profile, cancellation)?
        else {
            return Ok(None);
        };
        total = total
            .checked_add(term_cost)
            .ok_or(RankError::ScoreOverflow)?;
    }
    Ok(Some(Score::new(total)))
}

fn best_field<C>(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    cancellation: &C,
) -> Result<Option<(u32, FieldChoice)>, RankError>
where
    C: Cancellation,
{
    let mut best: Option<(u32, FieldChoice, &FieldId)> = None;
    for (field_index, field) in item.fields.iter().enumerate() {
        let field_cost = profile.cost_for(&field.id);
        for (value_index, value) in field.values.iter().enumerate() {
            let Some(alignment_cost) = score_cancellable(
                scratch,
                graph,
                value,
                profile.costs(),
                program.limits().max_dp_cells,
                cancellation,
            )?
            else {
                continue;
            };
            let combined = alignment_cost
                .checked_add(field_cost)
                .ok_or(RankError::ScoreOverflow)?;
            let choice = FieldChoice {
                field_index,
                value_index,
                alignment_cost,
            };
            let replace = best.is_none_or(|(current, current_choice, current_field)| {
                (combined, &field.id, value_index)
                    < (current, current_field, current_choice.value_index)
            });
            if replace {
                best = Some((combined, choice, &field.id));
            }
        }
    }
    Ok(best.map(|(cost, choice, _)| (cost, choice)))
}

pub(crate) fn highlights(
    program: &QueryProgram,
    item: &PreparedItem,
    expected_score: Score,
    profile: &SearchProfile,
) -> Result<Vec<Highlight>, RankError> {
    let mut grouped = BTreeMap::<(FieldId, usize), Vec<Range<usize>>>::new();
    let mut scratch = ScoreScratch::default();
    let mut total = 0u32;

    for term in program.terms() {
        let Some((term_cost, choice)) = best_field(
            &mut scratch,
            &term.graph,
            program,
            item,
            profile,
            &NeverCancelled,
        )?
        else {
            return Err(RankError::InconsistentTrace);
        };
        total = total
            .checked_add(term_cost)
            .ok_or(RankError::ScoreOverflow)?;

        let field = &item.fields[choice.field_index];
        let value = &field.values[choice.value_index];
        let Some((alignment_cost, positions)) = trace(
            &term.graph,
            value,
            profile.costs(),
            program.limits().max_dp_cells,
        )?
        else {
            return Err(RankError::InconsistentTrace);
        };
        if alignment_cost != choice.alignment_cost {
            return Err(RankError::InconsistentTrace);
        }
        grouped
            .entry((field.id.clone(), choice.value_index))
            .or_default()
            .extend(highlight_ranges(value, &positions));
    }

    if total != expected_score.cost() {
        return Err(RankError::InconsistentTrace);
    }

    let mut output = Vec::new();
    for ((field, value_index), mut ranges) in grouped {
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        let mut merged = Vec::<Range<usize>>::new();
        for range in ranges {
            if let Some(previous) = merged.last_mut() {
                if range.start <= previous.end {
                    previous.end = previous.end.max(range.end);
                    continue;
                }
            }
            merged.push(range);
        }
        output.extend(
            merged
                .into_iter()
                .map(|range| Highlight::new(field.clone(), value_index, range)),
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use crate::japanese::StaticExpander;
    use crate::model::{Batch, InterpretationKind, Normalization, SourceId};
    use crate::query::QueryCompiler;
    use crate::store::Store;

    use super::*;

    #[test]
    fn terms_may_match_different_fields_without_alias_bonus() {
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
        let mut scratch = ScoreScratch::default();
        let score = score_item(&mut scratch, &program, item, &SearchProfile::default())
            .expect("score")
            .expect("match");
        assert_eq!(score.cost(), 0);
        assert_eq!(
            highlights(&program, item, score, &SearchProfile::default())
                .expect("highlights")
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
}
