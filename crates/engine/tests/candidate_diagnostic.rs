use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateEvaluation, CandidateSurface, CandidateTermOutcome, Coverage, Engine,
    EngineConfig, EngineError, InterpretationKind, Item, ItemId, LiteralOnly, QueryLimits,
    Snapshot, SourceState, StoreRevision, TermMatch,
};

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
    let query_revision = engine.set_query("abc").expect("query");
    let snapshot = wait_for(&engine, query_revision, ready, 702);
    assert_eq!(snapshot.matched_items(), 2);
    assert_eq!(snapshot.results().len(), 2);

    let dense = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "dense"), query_revision)
        .expect("dense diagnosis");
    let gap = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "gap"), query_revision)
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

    let added = source
        .upsert(Item::new("later").field("title", "zz-no-match"))
        .expect("candidate arriving after query start");
    let _ = wait_for(&engine, query_revision, added.store_revision, 703);
    let gap_after_change = engine
        .diagnose_candidate(&ItemId::new(source.id().clone(), "gap"), query_revision)
        .expect("post-update priority diagnosis");
    assert_eq!(gap_after_change.priority_at_query_start, None);
    assert_eq!(gap_after_change.priority_snapshot_revision, Some(ready));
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
