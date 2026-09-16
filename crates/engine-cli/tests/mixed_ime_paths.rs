#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    CandidateEvaluation, CandidateText, Coverage, Engine, EngineConfig, FieldId, Item, ItemId,
    Limitation, MatchQuality, RepresentationKind, RepresentationProvider, RepresentationState,
    RomanKanaExpander, SourceState,
};

#[test]
fn mixed_ime_spelling_reaches_the_correct_unknown_han_without_guessing_its_reading() {
    let provider = reading::JapaneseReadingProvider::new().expect("embedded IPADIC");
    let field = FieldId::new("stem");
    let corpus = [("target", "今回𪚥しち"), ("decoy", "今回𪚢しち")];
    let engine = Engine::new_indexed(EngineConfig::default(), RomanKanaExpander::standard())
        .expect("indexed engine");
    let source = engine.create_source("mixed-ime").expect("source");
    source
        .set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )
        .expect("provider identity");
    let mut ids = Vec::new();
    for (key, stem) in corpus {
        let paths = provider
            .representations(CandidateText::new(&field, 0, stem))
            .expect("candidate readings");
        assert!(
            paths.iter().any(|path| {
                path.kind() == RepresentationKind::ReadingMixed && path.text().contains('𪚥')
            }) || key == "decoy"
        );
        let mut item = Item::new(key).field("stem", stem);
        for path in paths {
            item = item.representation(path);
        }
        source.upsert(item).expect("candidate registration");
        ids.push(ItemId::new(source.id().clone(), key));
    }
    source.set_state(SourceState::Ready).expect("source ready");

    let revision = engine.set_query("konkai𪚥shiti").expect("mixed IME query");
    let deadline = Instant::now() + Duration::from_secs(10);
    let snapshot = loop {
        let snapshot = engine.latest_snapshot().expect("latest snapshot");
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "mixed query did not complete");
        thread::sleep(Duration::from_millis(1));
    };
    let target = engine
        .diagnose_candidate(&ids[0], revision)
        .expect("target diagnosis");
    let decoy = engine
        .diagnose_candidate(&ids[1], revision)
        .expect("decoy diagnosis");
    assert!(
        matches!(target.evaluation, CandidateEvaluation::Matched { .. }),
        "hybrid shi+ti must reach the target's ordered mixed reading"
    );
    assert!(
        !matches!(decoy.evaluation, CandidateEvaluation::Matched { .. }),
        "an unknown Han literal must remain exact"
    );
    let result = snapshot
        .results()
        .iter()
        .find(|result| result.item_id() == &ids[0])
        .expect("target must be visible in the final Top-K");
    assert!(
        snapshot
            .results()
            .iter()
            .all(|result| result.item_id() != &ids[1])
    );
    let evidence = result
        .evidence()
        .iter()
        .find(|evidence| evidence.representation_kind() == Some(RepresentationKind::ReadingMixed))
        .expect("mixed kana provenance");
    assert_eq!(evidence.quality(), MatchQuality::MixedReading);
    let unknown = "今回".len().."今回𪚥".len();
    assert!(
        evidence
            .original_ranges()
            .iter()
            .any(|range| { range.start <= unknown.start && range.end >= unknown.end })
    );
    assert!(result.highlights().iter().all(|range| {
        range.field_id().as_str() == "stem" && range.byte_range().end <= "今回𪚥しち".len()
    }));
    engine.shutdown().expect("engine shutdown");
}

#[test]
fn mixed_surface_and_reading_must_align_within_one_original_value() {
    let provider = reading::JapaneseReadingProvider::new().expect("embedded IPADIC");
    let field = FieldId::new("stem");
    let corpus = [
        ("target", "消化器内科"),
        ("reverse", "内科消化器"),
        ("different", "消化器外科"),
    ];
    let engine = Engine::new_indexed(EngineConfig::default(), RomanKanaExpander::standard())
        .expect("indexed engine");
    let source = engine.create_source("joint-reading").expect("source");
    source
        .set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )
        .expect("provider identity");
    let mut ids = Vec::new();
    for (key, stem) in corpus {
        let paths = provider
            .representations(CandidateText::new(&field, 0, stem))
            .expect("candidate readings");
        if key == "target" {
            let full = paths
                .iter()
                .find(|path| {
                    path.kind() == RepresentationKind::ReadingKana
                        && path.text() == "しょうかきないか"
                })
                .expect("full compound reading");
            assert!(
                full.origins().len() >= 2,
                "word ranges must permit switching"
            );
            let keys = paths
                .iter()
                .find(|path| {
                    path.kind() == RepresentationKind::ReadingRomaji
                        && path.text() == "shoukakinaika"
                })
                .expect("full compound IME keys");
            assert!(
                keys.origins().len() >= 2,
                "key ranges must preserve the same word boundaries"
            );
        }
        let mut item = Item::new(key).field("stem", stem);
        for path in paths {
            item = item.representation(path);
        }
        source.upsert(item).expect("candidate registration");
        ids.push(ItemId::new(source.id().clone(), key));
    }
    source.set_state(SourceState::Ready).expect("source ready");

    for (query, expected_kind) in [
        ("消化器naika", RepresentationKind::ReadingKana),
        ("しょうかき内科", RepresentationKind::ReadingKana),
        ("消化器nka", RepresentationKind::ReadingRomaji),
    ] {
        let revision = engine.set_query(query).expect("mixed query");
        let deadline = Instant::now() + Duration::from_secs(10);
        let snapshot = loop {
            let snapshot = engine.latest_snapshot().expect("latest snapshot");
            if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "mixed query did not complete");
            thread::sleep(Duration::from_millis(1));
        };
        let target = engine
            .diagnose_candidate(&ids[0], revision)
            .expect("target diagnosis");
        assert!(
            matches!(target.evaluation, CandidateEvaluation::Matched { .. }),
            "{query} must reach the target through one ordered candidate value"
        );
        assert_eq!(snapshot.results()[0].item_id(), &ids[0]);
        let evidence = snapshot.results()[0]
            .evidence()
            .iter()
            .find(|evidence| evidence.quality() == MatchQuality::MixedReading)
            .expect("joint original/reading evidence");
        assert_eq!(evidence.representation_kind(), Some(expected_kind));
        assert!(
            evidence
                .original_ranges()
                .iter()
                .any(|range| range.start == 0 && range.end == "消化器内科".len())
        );
        assert!(snapshot.results()[0].highlights().iter().any(|highlight| {
            highlight.field_id() == &field
                && highlight.byte_range().start == 0
                && highlight.byte_range().end == "消化器内科".len()
        }));
        for decoy in &ids[1..] {
            let diagnosis = engine
                .diagnose_candidate(decoy, revision)
                .expect("decoy diagnosis");
            assert!(
                !matches!(diagnosis.evaluation, CandidateEvaluation::Matched { .. }),
                "{query} must not reverse words or change the reading"
            );
        }
    }
    let prior = engine.latest_snapshot().expect("prior snapshot");
    let updated_stem = "消化器外科";
    let mut updated = Item::new("target").field("stem", updated_stem);
    for path in provider
        .representations(CandidateText::new(&field, 0, updated_stem))
        .expect("updated readings")
    {
        updated = updated.representation(path);
    }
    source.upsert(updated).expect("replace the matched value");
    let deadline = Instant::now() + Duration::from_secs(10);
    let refreshed = loop {
        let snapshot = engine.latest_snapshot().expect("updated snapshot");
        if snapshot.store_revision() > prior.store_revision()
            && snapshot.query_revision() == prior.query_revision()
            && snapshot.coverage() == Coverage::Complete
        {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "updated query did not complete");
        thread::sleep(Duration::from_millis(1));
    };
    assert!(
        refreshed
            .results()
            .iter()
            .all(|result| result.item_id() != &ids[0]),
        "a removed mixed path must not remain in the current snapshot"
    );
    engine.shutdown().expect("engine shutdown");
}

#[test]
fn joint_budget_limit_reports_a_missing_route_without_erasing_an_original_match() {
    let provider = reading::JapaneseReadingProvider::new().expect("embedded IPADIC");
    let mut config = EngineConfig::default();
    config.query_limits.max_dp_cells = 700;
    let engine =
        Engine::new_indexed(config, RomanKanaExpander::standard()).expect("indexed engine");
    let source = engine.create_source("joint-budget").expect("source");
    source
        .set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )
        .expect("provider identity");
    let field = FieldId::new("stem");
    for (key, stem) in [("joint-only", "消化器内科"), ("literal", "消化器内科a")] {
        let mut item = Item::new(key).field("stem", stem);
        for path in provider
            .representations(CandidateText::new(&field, 0, stem))
            .expect("candidate readings")
        {
            item = item.representation(path);
        }
        source.upsert(item).expect("candidate registration");
    }
    source.set_state(SourceState::Ready).expect("source ready");

    let literal_revision = engine.set_query("消化器内科a").expect("literal query");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = engine.latest_snapshot().expect("latest snapshot");
        if snapshot.query_revision() == literal_revision
            && snapshot.coverage() == Coverage::Complete
        {
            break;
        }
        assert!(Instant::now() < deadline, "literal query did not complete");
        thread::sleep(Duration::from_millis(1));
    }
    let literal_id = ItemId::new(source.id().clone(), "literal");
    assert!(matches!(
        engine
            .diagnose_candidate(&literal_id, literal_revision)
            .expect("literal diagnosis")
            .evaluation,
        CandidateEvaluation::Matched { .. }
    ));

    let joint_revision = engine.set_query("消化器naika").expect("joint query");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = engine.latest_snapshot().expect("latest snapshot");
        if snapshot.query_revision() == joint_revision && snapshot.coverage() == Coverage::Complete
        {
            break;
        }
        assert!(Instant::now() < deadline, "joint query did not complete");
        thread::sleep(Duration::from_millis(1));
    }
    let joint_id = ItemId::new(source.id().clone(), "joint-only");
    assert!(matches!(
        engine
            .diagnose_candidate(&joint_id, joint_revision)
            .expect("joint diagnosis")
            .evaluation,
        CandidateEvaluation::Error(Limitation::ResourceLimit { .. })
    ));
    engine.shutdown().expect("engine shutdown");
}
