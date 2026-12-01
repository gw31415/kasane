use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateEvaluation, Confidence, Coverage, Engine, EngineConfig, FieldId, Item, ItemId,
    OriginSpan, ProviderIdentity, RepresentationInput, RepresentationKind, RomanKanaExpander,
    SearchProfile, Snapshot, SourceState,
};

fn reading(stem: &str, kana: &str, provider: &ProviderIdentity) -> RepresentationInput {
    RepresentationInput::new(
        RepresentationKind::ReadingKana,
        kana,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..stem.len(),
            0..kana.len(),
        )],
        provider.clone(),
        Confidence::CERTAIN,
        0,
    )
}

fn complete(engine: &Engine, query: &str) -> Snapshot {
    let revision = engine.set_query(query).expect("query");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            assert!(snapshot.limitations().is_empty());
            return snapshot;
        }
        assert!(Instant::now() < deadline, "query {query:?} timed out");
        thread::sleep(Duration::from_millis(1));
    }
}

fn keys(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .results()
        .iter()
        .map(|result| result.item_id().key_utf8().expect("fixture UTF-8 ID"))
        .collect()
}

#[test]
fn dictionary_free_ime_connects_konkai_and_keeps_literals_first() {
    let provider = ProviderIdentity::new("manual-reading", "1", 1).expect("provider");
    let engine = Engine::new(
        EngineConfig {
            profile: SearchProfile::default()
                .field_cost("stem", 0)
                .protect_original_exact("stem"),
            ..EngineConfig::default()
        },
        RomanKanaExpander::standard(),
    )
    .expect("dictionary-free engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .apply_batch(
            Batch::new()
                .upsert(
                    Item::new("konkai")
                        .field("stem", "今回")
                        .representation(reading("今回", "こんかい", &provider)),
                )
                .upsert(Item::new("sushi-exact").field("stem", "sushi"))
                .upsert(Item::new("sushi-kana").field("stem", "すし"))
                .upsert(Item::new("to-exact").field("stem", "to"))
                .upsert(Item::new("to-kana").field("stem", "と"))
                .upsert(Item::new("2mg").field("stem", "2mg"))
                .upsert(Item::new("20mg").field("stem", "20mg")),
        )
        .expect("fixed corpus");
    source.set_state(SourceState::Ready).expect("ready");

    let result = complete(&engine, "konkai");
    assert!(keys(&result).contains(&"konkai"));
    let id = ItemId::new(source.id().clone(), "konkai");
    let diagnosis = engine
        .diagnose_candidate(&id, result.query_revision())
        .expect("labelled candidate");
    assert!(matches!(
        diagnosis.evaluation,
        CandidateEvaluation::Matched { .. }
    ));
    assert!(
        diagnosis
            .representation_kinds
            .contains(&RepresentationKind::ReadingKana)
    );

    let sushi = complete(&engine, "sushi");
    assert_eq!(keys(&sushi).first(), Some(&"sushi-exact"));
    assert!(keys(&sushi).contains(&"sushi-kana"));

    // A complete two-letter syllable is read as kana too, after the literal.
    let short = complete(&engine, "to");
    assert_eq!(keys(&short), vec!["to-exact", "to-kana"]);

    let dose = complete(&engine, "2mg");
    assert_eq!(keys(&dose).first(), Some(&"2mg"));
    assert!(!keys(&dose).contains(&"20mg"));
    engine.shutdown().expect("shutdown");
}
