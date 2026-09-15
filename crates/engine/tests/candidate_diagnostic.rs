use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateCounterfactual, CandidateEvaluation, CandidateProbeOutcome, CandidateSurface,
    CandidateTermOutcome, Confidence, Coverage, Engine, EngineConfig, EngineError, FieldId,
    InterpretationKind, Item, ItemId, LiteralOnly, OriginSpan, ProviderIdentity, QueryLimits,
    RepresentationInput, RepresentationKind, SearchProfile, Snapshot, SourceState, StoreRevision,
    TermMatch,
};

fn proposed_reading(kind: RepresentationKind, original: &str, text: &str) -> RepresentationInput {
    RepresentationInput::new(
        kind,
        text,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..original.len(),
            0..text.len(),
        )],
        ProviderIdentity::new("counterfactual-fixture", "1", 1).expect("identity"),
        Confidence::CERTAIN,
        0,
    )
}

#[test]
fn counterfactual_matrix_separates_candidate_and_query_surface_hypotheses() {
    let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
    let source = engine.create_source("hypotheses").expect("source");
    source
        .upsert(Item::new("name").field("stem", "桜町"))
        .expect("original candidate");
    let ready = source.set_state(SourceState::Ready).expect("source ready");
    let revision = engine.set_query("sakuramachi").expect("observed query");
    let complete = wait_for(&engine, revision, ready, 1);
    assert!(complete.results().is_empty());
    let id = ItemId::new(source.id().clone(), "name");

    let candidate_side = engine
        .diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new().representation(proposed_reading(
                RepresentationKind::ReadingRomaji,
                "桜町",
                "sakuramachi",
            )),
        )
        .expect("candidate-only alternative");
    assert_eq!(candidate_side.baseline, CandidateProbeOutcome::Unmatched);
    assert!(matches!(
        candidate_side.candidate_only,
        Some(CandidateProbeOutcome::Matched(_))
    ));
    assert!(candidate_side.query_only.is_none());
    assert!(candidate_side.joint.is_none());

    let query_side = engine
        .diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new().query("桜町"),
        )
        .expect("query-only alternative");
    assert_eq!(query_side.baseline, CandidateProbeOutcome::Unmatched);
    assert!(query_side.candidate_only.is_none());
    assert!(matches!(
        query_side.query_only,
        Some(CandidateProbeOutcome::Matched(_))
    ));
    assert!(query_side.joint.is_none());

    let either = engine
        .diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new()
                .representation(proposed_reading(
                    RepresentationKind::ReadingRomaji,
                    "桜町",
                    "sakuramachi",
                ))
                .query("桜町"),
        )
        .expect("independent alternatives");
    assert_eq!(either.query_revision, revision);
    assert_eq!(either.store_revision, complete.store_revision());
    assert_eq!(either.baseline, CandidateProbeOutcome::Unmatched);
    assert!(matches!(
        either.candidate_only,
        Some(CandidateProbeOutcome::Matched(_))
    ));
    assert!(matches!(
        either.query_only,
        Some(CandidateProbeOutcome::Matched(_))
    ));
    assert!(matches!(
        either.joint,
        Some(CandidateProbeOutcome::Matched(_))
    ));

    let joint = engine
        .diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new()
                .representation(proposed_reading(
                    RepresentationKind::ReadingKana,
                    "桜町",
                    "さくらまち",
                ))
                .query("さくらまち"),
        )
        .expect("joint alternatives");
    assert_eq!(joint.baseline, CandidateProbeOutcome::Unmatched);
    assert_eq!(joint.candidate_only, Some(CandidateProbeOutcome::Unmatched));
    assert_eq!(joint.query_only, Some(CandidateProbeOutcome::Unmatched));
    assert!(matches!(
        joint.joint,
        Some(CandidateProbeOutcome::Matched(_))
    ));

    let actual = engine
        .diagnose_candidate(&id, revision)
        .expect("actual candidate remains unchanged");
    assert_eq!(actual.evaluation, CandidateEvaluation::Unmatched);
    assert!(actual.representation_kinds.is_empty());
    let after_probes = engine.latest_snapshot().expect("snapshot");
    assert_eq!(after_probes.query_revision(), revision);
    assert_eq!(after_probes.store_revision(), complete.store_revision());
    assert!(
        after_probes.results().is_empty(),
        "probes must not publish a synthetic result"
    );
    assert!(matches!(
        engine.diagnose_candidate_counterfactual(&id, revision, CandidateCounterfactual::new()),
        Err(EngineError::CounterfactualHypothesisMissing)
    ));
    assert!(matches!(
        engine.diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new().query(" ")
        ),
        Err(EngineError::CounterfactualQueryEmpty)
    ));
    let invalid_origin = RepresentationInput::new(
        RepresentationKind::ReadingRomaji,
        "sakuramachi",
        vec![OriginSpan::new(
            FieldId::new("missing"),
            0,
            0.."桜町".len(),
            0.."sakuramachi".len(),
        )],
        ProviderIdentity::new("counterfactual-fixture", "1", 1).expect("identity"),
        Confidence::CERTAIN,
        0,
    );
    assert!(matches!(
        engine.diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new().representation(invalid_origin)
        ),
        Err(EngineError::CounterfactualOriginMissing)
    ));

    let next = engine.set_query("桜町").expect("new query");
    let _ = wait_for(&engine, next, ready, 1);
    assert!(matches!(
        engine.diagnose_candidate_counterfactual(
            &id,
            revision,
            CandidateCounterfactual::new().query("桜町")
        ),
        Err(EngineError::StaleQueryRevision { .. })
    ));
    engine.shutdown().expect("shutdown");
}

#[test]
fn term_probe_uses_the_live_field_cost_profile() {
    let engine = Engine::new(
        EngineConfig {
            profile: SearchProfile::default()
                .field_cost("expensive", 100)
                .field_cost("cheap", 0),
            ..EngineConfig::default()
        },
        LiteralOnly,
    )
    .expect("engine");
    let source = engine.create_source("profile").expect("source");
    source
        .upsert(
            Item::new("target")
                .field("expensive", "needle")
                .field("cheap", "needle"),
        )
        .expect("candidate");
    let ready = source.set_state(SourceState::Ready).expect("source ready");
    let revision = engine.set_query("needle").expect("query");
    let _ = wait_for(&engine, revision, ready, 1);
    let diagnostic = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "target"), revision)
        .expect("diagnosis");
    assert!(matches!(
        diagnostic.evaluation,
        CandidateEvaluation::Matched { score, .. } if score.cost() == 0
    ));
    assert!(matches!(
        diagnostic.term_evaluations[0].outcome,
        CandidateTermOutcome::Matched { cost: 0, .. }
    ));
    engine.shutdown().expect("shutdown");
}

#[test]
fn diagnostic_separates_a_ranked_match_from_a_displayed_match_after_updates() {
    let engine = Engine::new(
        EngineConfig {
            result_limit: NonZeroUsize::new(1).expect("one result"),
            ..EngineConfig::default()
        },
        LiteralOnly,
    )
    .expect("engine");
    let source = engine.create_source("diagnostic").expect("source");
    for (key, rank_hint) in [("a", 10), ("b", 5), ("c", 0)] {
        source
            .upsert(Item::new(key).field("stem", "target").rank_hint(rank_hint))
            .expect("register candidate");
    }
    let ready_revision = source.set_state(SourceState::Ready).expect("source ready");
    let query_revision = engine.set_query("target").expect("query");
    let complete = wait_for(&engine, query_revision, ready_revision, 3);
    assert_eq!(complete.matched_items(), 3);
    assert_eq!(complete.results().len(), 1);
    assert_eq!(complete.results()[0].item_id().key_utf8(), Some("a"));

    for (key, rank, displayed) in [("a", 0, Some(0)), ("b", 1, None), ("c", 2, None)] {
        let id = ItemId::new(source.id().clone(), key);
        let diagnostic = engine
            .diagnose_candidate(&id, query_revision)
            .expect("current candidate diagnosis");
        assert!(diagnostic.snapshot_current);
        assert!(diagnostic.limitations.is_empty());
        assert!(matches!(
            diagnostic.evaluation,
            CandidateEvaluation::Matched {
                rank: Some(found),
                ..
            } if found == rank
        ));
        assert_eq!(diagnostic.displayed_rank, displayed);
    }

    let changed = source
        .upsert(Item::new("b").field("stem", "different"))
        .expect("replace second candidate");
    let updated = wait_for(&engine, query_revision, changed.store_revision, 3);
    assert_eq!(updated.matched_items(), 2);
    let b = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "b"), query_revision)
        .expect("updated candidate diagnosis");
    assert_eq!(b.evaluation, CandidateEvaluation::Unmatched);
    let c = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "c"), query_revision)
        .expect("next-ranked candidate diagnosis");
    assert!(matches!(
        c.evaluation,
        CandidateEvaluation::Matched { rank: Some(1), .. }
    ));

    let removed = source.remove("a").expect("remove top candidate");
    let promoted = wait_for(&engine, query_revision, removed.store_revision, 2);
    assert_eq!(promoted.results()[0].item_id().key_utf8(), Some("c"));
    let c = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "c"), query_revision)
        .expect("promoted candidate diagnosis");
    assert!(matches!(
        c.evaluation,
        CandidateEvaluation::Matched { rank: Some(0), .. }
    ));
    assert_eq!(c.displayed_rank, Some(0));
    let a = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "a"), query_revision)
        .expect("removed candidate diagnosis");
    assert_eq!(a.evaluation, CandidateEvaluation::NotRegistered);
    assert!(a.term_evaluations.is_empty());

    let next_query = engine.set_query("different").expect("next query");
    let _ = wait_for(&engine, next_query, removed.store_revision, 2);
    assert!(matches!(
        engine.diagnose_candidate(&ItemId::new(source.id().clone(), "a"), query_revision),
        Err(EngineError::StaleQueryRevision { .. })
    ));
    engine.shutdown().expect("shutdown");
}

#[test]
fn diagnostic_reports_a_scoring_limit_instead_of_calling_it_no_match() {
    let engine = Engine::new(
        EngineConfig {
            query_limits: QueryLimits {
                max_dp_cells: 1,
                ..QueryLimits::default()
            },
            ..EngineConfig::default()
        },
        LiteralOnly,
    )
    .expect("engine");
    let source = engine.create_source("limited").expect("source");
    let registered = source
        .upsert(Item::new("large").field("title", "alpha"))
        .expect("register candidate");
    let query_revision = engine.set_query("a").expect("query");
    let snapshot = wait_for(&engine, query_revision, registered.store_revision, 1);
    assert!(snapshot.results().is_empty());
    assert!(!snapshot.limitations().is_empty());
    let diagnostic = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "large"), query_revision)
        .expect("limited candidate diagnosis");
    assert!(matches!(
        diagnostic.evaluation,
        CandidateEvaluation::Error(_)
    ));
    assert!(!diagnostic.limitations.is_empty());
    assert!(diagnostic.snapshot_current);
    assert!(matches!(
        diagnostic.term_evaluations[0].outcome,
        CandidateTermOutcome::Error(_)
    ));
    let counterfactual = engine
        .diagnose_candidate_counterfactual(
            &ItemId::new(source.id().clone(), "large"),
            query_revision,
            CandidateCounterfactual::new().query("a"),
        )
        .expect("limited counterfactual");
    assert!(matches!(
        counterfactual.baseline,
        CandidateProbeOutcome::Error(_)
    ));
    assert!(matches!(
        counterfactual.query_only,
        Some(CandidateProbeOutcome::Error(_))
    ));
    engine.shutdown().expect("shutdown");
}

#[test]
fn diagnostic_rechecks_all_and_terms_and_preserves_contiguous_numeric_rules() {
    let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
    let source = engine.create_source("terms").expect("source");
    source
        .upsert(Item::new("partial").field("title", "alpha gamma"))
        .expect("partial candidate");
    source
        .upsert(Item::new("complete").field("title", "alpha beta"))
        .expect("complete candidate");
    let ready = source.set_state(SourceState::Ready).expect("source ready");
    let query_revision = engine.set_query("alpha beta").expect("AND query");
    let snapshot = wait_for(&engine, query_revision, ready, 2);
    assert_eq!(snapshot.matched_items(), 1);
    let partial = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "partial"), query_revision)
        .expect("partial diagnosis");
    assert_eq!(partial.evaluation, CandidateEvaluation::Unmatched);
    assert_eq!(partial.term_evaluations.len(), 2);
    assert_eq!(partial.term_evaluations[0].match_kind, TermMatch::Fuzzy);
    assert!(matches!(
        partial.term_evaluations[0].outcome,
        CandidateTermOutcome::Matched {
            surface: CandidateSurface::Original,
            interpretation: Some(InterpretationKind::Literal),
            typing_correction: false,
            ..
        }
    ));
    assert_eq!(
        partial.term_evaluations[1].outcome,
        CandidateTermOutcome::Unmatched
    );
    let complete = engine
        .diagnose_candidate(
            &ItemId::new(source.id().clone(), "complete"),
            query_revision,
        )
        .expect("complete diagnosis");
    assert!(matches!(
        complete.evaluation,
        CandidateEvaluation::Matched { rank: Some(0), .. }
    ));
    assert!(
        complete
            .term_evaluations
            .iter()
            .all(|term| matches!(term.outcome, CandidateTermOutcome::Matched { .. }))
    );

    let added = source
        .upsert(Item::new("numeric").field("title", "20mg"))
        .expect("numeric candidate");
    let numeric_query = engine.set_query("2mg").expect("protected numeric query");
    let numeric_snapshot = wait_for(&engine, numeric_query, added.store_revision, 3);
    assert!(
        !numeric_snapshot
            .results()
            .iter()
            .any(|result| { result.item_id().key_utf8() == Some("numeric") })
    );
    let numeric = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "numeric"), numeric_query)
        .expect("numeric diagnosis");
    assert_eq!(numeric.evaluation, CandidateEvaluation::Unmatched);
    assert_eq!(numeric.term_evaluations.len(), 1);
    assert_eq!(
        numeric.term_evaluations[0].match_kind,
        TermMatch::Contiguous
    );
    assert_eq!(
        numeric.term_evaluations[0].outcome,
        CandidateTermOutcome::Unmatched
    );
    engine.shutdown().expect("shutdown");
}

#[test]
fn indexed_priority_miss_still_reaches_the_final_matcher() {
    let engine = Engine::new_indexed(
        EngineConfig {
            result_limit: NonZeroUsize::new(2).expect("two results"),
            ..EngineConfig::default()
        },
        LiteralOnly,
    )
    .expect("indexed engine");
    let source = engine.create_source("priority").expect("source");
    let mut batch = Batch::new();
    for number in 0..700 {
        batch = batch.upsert(Item::new(format!("decoy-{number:03}")).field("title", "axxxq"));
    }
    batch = batch
        .upsert(Item::new("dense").field("stem", "xabcx"))
        .upsert(Item::new("gap").field("title", "axxxbxxxc"));
    source.apply_batch(batch).expect("priority fixture");
    let ready = source.set_state(SourceState::Ready).expect("source ready");
    let dense_id = ItemId::new(source.id().clone(), "dense");
    let gap_id = ItemId::new(source.id().clone(), "gap");
    engine
        .watch_candidate_timing(Some(&dense_id))
        .expect("watch dense before query");
    let query_revision = engine.set_query("abc").expect("query");
    let snapshot = wait_for(&engine, query_revision, ready, 702);
    assert_eq!(snapshot.matched_items(), 2);
    assert_eq!(snapshot.results().len(), 2);

    let dense = engine
        .diagnose_candidate(&dense_id, query_revision)
        .expect("dense diagnosis");
    let gap = engine
        .diagnose_candidate(&gap_id, query_revision)
        .expect("gap diagnosis");
    assert_eq!(dense.priority_at_query_start, Some(true));
    assert_eq!(gap.priority_at_query_start, Some(false));
    assert_eq!(dense.priority_snapshot_revision, Some(ready));
    assert_eq!(gap.priority_snapshot_revision, Some(ready));
    assert!(matches!(
        dense.evaluation,
        CandidateEvaluation::Matched { rank: Some(0), .. }
    ));
    assert!(matches!(
        gap.evaluation,
        CandidateEvaluation::Matched { rank: Some(1), .. }
    ));
    assert_eq!(gap.displayed_rank, Some(1));
    assert!(
        gap.timing.is_none(),
        "only the watched candidate has timings"
    );
    let dense_timing = dense.timing.expect("watched dense timing");
    assert_eq!(dense_timing.item_revision, dense.item_revision);
    assert!(dense_timing.initial_scheduled.is_some());
    assert!(dense_timing.priority_scheduled.is_some());
    assert!(dense_timing.update_scheduled.is_none());
    assert!(dense_timing.evaluation_received.is_some());
    assert!(dense_timing.first_snapshot.is_some());
    assert!(
        dense_timing.priority_scheduled <= dense_timing.evaluation_received
            && dense_timing.evaluation_received <= dense_timing.first_snapshot
    );

    let added = source
        .upsert(Item::new("later").field("title", "zz-no-match"))
        .expect("candidate arriving after query start");
    let _ = wait_for(&engine, query_revision, added.store_revision, 703);
    let gap_after_change = engine
        .diagnose_candidate(&gap_id, query_revision)
        .expect("post-update priority diagnosis");
    assert_eq!(gap_after_change.priority_at_query_start, None);
    assert_eq!(gap_after_change.priority_snapshot_revision, Some(ready));

    engine
        .watch_candidate_timing(Some(&gap_id))
        .expect("watch complement candidate");
    let complement_query = engine.set_query("abc").expect("repeat query");
    let _ = wait_for(&engine, complement_query, added.store_revision, 703);
    let complement = engine
        .diagnose_candidate(&gap_id, complement_query)
        .expect("complement timing");
    assert_eq!(complement.priority_at_query_start, Some(false));
    let complement_timing = complement.timing.expect("watched complement timing");
    assert!(complement_timing.initial_scheduled.is_some());
    assert!(complement_timing.priority_scheduled.is_none());
    assert!(complement_timing.evaluation_received.is_some());
    assert!(complement_timing.first_snapshot.is_some());
    assert!(complement_timing.evaluation_received <= complement_timing.first_snapshot);

    let arrival_id = ItemId::new(source.id().clone(), "arrival");
    engine
        .watch_candidate_timing(Some(&arrival_id))
        .expect("watch future candidate");
    let arrival_query = engine.set_query("abc").expect("arrival query");
    let _ = wait_for(&engine, arrival_query, added.store_revision, 703);
    let arriving = source
        .upsert(Item::new("arrival").field("stem", "abc"))
        .expect("register after query start");
    let _ = wait_for(&engine, arrival_query, arriving.store_revision, 704);
    let arrival = engine
        .diagnose_candidate(&arrival_id, arrival_query)
        .expect("arrival timing");
    let arrival_timing = arrival.timing.expect("watched arriving item");
    assert_eq!(arrival_timing.item_revision, arrival.item_revision);
    assert!(arrival_timing.initial_scheduled.is_none());
    assert!(arrival_timing.priority_scheduled.is_none());
    assert!(arrival_timing.update_scheduled.is_some());
    assert!(arrival_timing.evaluation_received.is_some());
    assert!(arrival_timing.first_snapshot.is_some());
    assert!(arrival_timing.update_scheduled <= arrival_timing.evaluation_received);
    assert!(arrival_timing.evaluation_received <= arrival_timing.first_snapshot);

    let replaced = source
        .upsert(Item::new("arrival").field("stem", "unrelated"))
        .expect("replace watched item");
    let _ = wait_for(&engine, arrival_query, replaced.store_revision, 704);
    let replacement = engine
        .diagnose_candidate(&arrival_id, arrival_query)
        .expect("replacement timing");
    assert_eq!(replacement.evaluation, CandidateEvaluation::Unmatched);
    let replacement_timing = replacement.timing.expect("watched replacement");
    assert_eq!(replacement_timing.item_revision, replacement.item_revision);
    assert!(replacement_timing.update_scheduled.is_some());
    assert!(replacement_timing.evaluation_received.is_some());
    assert!(replacement_timing.first_snapshot.is_none());

    engine
        .watch_candidate_timing(None)
        .expect("disable candidate watch");
    assert!(
        engine
            .diagnose_candidate(&arrival_id, arrival_query)
            .expect("unwatched diagnosis")
            .timing
            .is_none()
    );
    engine.shutdown().expect("shutdown");
}

fn wait_for(
    engine: &Engine,
    query_revision: kasane_engine::QueryRevision,
    minimum_revision: StoreRevision,
    known: usize,
) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if snapshot.query_revision() == query_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot.store_revision() >= minimum_revision
            && snapshot.known_items() == known
            && snapshot.evaluated_items() == known
        {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "diagnostic search timed out");
        thread::sleep(Duration::from_millis(1));
    }
}
