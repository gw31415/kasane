#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    CandidateEvaluation, CandidateText, Coverage, Engine, EngineConfig, FieldId, Item, ItemId,
    MatchQuality, RepresentationKind, RepresentationProvider, RepresentationState,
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
