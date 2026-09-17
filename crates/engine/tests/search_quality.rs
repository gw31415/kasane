#![cfg(feature = "migemo")]

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Confidence, Coverage, DictionarySegmentation, Engine, EngineConfig, FieldId, Item,
    JapaneseExpander, LiteralOnly, OriginSpan, ProviderIdentity, RepresentationInput,
    RepresentationKind, RustMigemo, SearchProfile, SourceState, TypoConfig, TypoExpanding,
};
use rustmigemo::migemo::compact_dictionary_builder;

const STEM_FIELD: &str = "stem";
const NAME_FIELD: &str = "name";
const PATH_FIELD: &str = "path";

#[test]
fn input_side_segmentation_reaches_a_two_word_compound_without_a_whole_entry() {
    let bytes = compound_dictionary();
    let without_segmentation = search(
        RustMigemo::from_bytes(bytes.clone()).expect("fixture dictionary"),
        compound_candidates(false),
        "syokakinaika",
    );
    let with_segmentation = search(
        RustMigemo::from_bytes(bytes)
            .expect("fixture dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
        compound_candidates(false),
        "syokakinaika",
    );

    assert!(!contains(&without_segmentation, "digestive"));
    assert!(contains(&with_segmentation, "digestive"));
    assert!(contains(&with_segmentation, "fire"));
    assert!(!contains(&with_segmentation, "reversed"));
}

#[test]
fn lattice_segmentation_reaches_three_parts_without_reversing_them() {
    let bytes = three_part_dictionary();
    let candidates = vec![
        file_item("metropolitan", "fixture/東京都庁.txt"),
        file_item("reversed", "fixture/庁都東京.txt"),
    ];
    let two_part = search(
        RustMigemo::from_bytes(bytes.clone())
            .expect("fixture dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
        candidates.clone(),
        "toukyoutochou",
    );
    let lattice = search(
        TypoExpanding::new(
            RustMigemo::from_bytes(bytes)
                .expect("fixture dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::LATTICE),
        ),
        candidates,
        "toukyoutochou",
    );

    assert!(!contains(&two_part, "metropolitan"));
    assert!(contains(&lattice, "metropolitan"));
    assert!(!contains(&lattice, "reversed"));
}

#[test]
fn lattice_segmentation_keeps_short_compounds_opt_in() {
    let bytes = three_part_dictionary();
    let candidates = vec![file_item("short", "fixture/都庁.txt")];
    let guarded = search(
        RustMigemo::from_bytes(bytes.clone())
            .expect("fixture dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::LATTICE),
        candidates.clone(),
        "tochou",
    );
    let enabled = search(
        RustMigemo::from_bytes(bytes)
            .expect("fixture dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::LATTICE.min_reading_chars(4)),
        candidates,
        "tochou",
    );

    assert!(!contains(&guarded, "short"));
    assert!(contains(&enabled, "short"));
}

#[test]
fn abc_fixture_records_the_current_reachability_boundary() {
    let bytes = compound_dictionary();
    let input_side = |query| {
        search(
            RustMigemo::from_bytes(bytes.clone())
                .expect("fixture dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
            compound_candidates(false),
            query,
        )
    };
    let candidate_side = |query| search(LiteralOnly, compound_candidates(true), query);
    let hybrid = |query| {
        search(
            RustMigemo::from_bytes(bytes.clone())
                .expect("fixture dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
            compound_candidates(true),
            query,
        )
    };

    let input_compound = input_side("syokakinaika");
    let candidate_compound = candidate_side("syokakinaika");
    let hybrid_compound = hybrid("syokakinaika");
    for results in [&input_compound, &candidate_compound, &hybrid_compound] {
        assert!(contains(results, "digestive"));
        assert!(contains(results, "fire"), "same reading stays ambiguous");
        assert!(!contains(results, "reversed"));
        assert_before(results, "digestive", "noise");
    }

    assert!(contains(&input_compound, "input-only"));
    assert!(!contains(&candidate_compound, "input-only"));
    assert!(contains(&hybrid_compound, "input-only"));

    let input_typo = input_side("shkakinaika");
    let candidate_typo = candidate_side("shkakinaika");
    let hybrid_typo = hybrid("shkakinaika");
    assert!(!contains(&input_typo, "digestive"));
    assert!(!contains(&input_typo, "input-only"));
    assert!(contains(&candidate_typo, "digestive"));
    assert!(contains(&hybrid_typo, "digestive"));
}

#[test]
fn input_side_typo_fallback_reaches_a_compound_without_candidate_readings() {
    let expander = TypoExpanding::new(
        RustMigemo::from_bytes(compound_dictionary())
            .expect("fixture dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
    );
    let mut candidates = compound_candidates(false);
    candidates.push(file_item("kana-only-decoy", "fixture/しょかきないか.txt"));
    let corrected = search(expander, candidates, "shkakinaika");
    assert!(contains(&corrected, "digestive"));
    assert!(contains(&corrected, "input-only"));
    assert!(!contains(&corrected, "reversed"));
    assert!(!contains(&corrected, "kana-only-decoy"));
}

#[test]
fn dense_name_matches_rank_before_an_accidental_path_subsequence() {
    let items = vec![
        file_item("a-roman", "Downloads/tamitti.jpg"),
        file_item("b-japanese", "Downloads/たみっち.jpg"),
        file_item("z-noise", "Library/t-a-m-i-t-t-i/noise.txt"),
    ];
    let expander = || RustMigemo::from_bytes(compound_dictionary()).expect("fixture dictionary");
    let results = search(expander(), items.clone(), "tamitti");

    assert_before(&results, "a-roman", "z-noise");
    assert_before(&results, "b-japanese", "z-noise");

    let top_two = search_with_limit(
        expander(),
        items,
        "tamitti",
        NonZeroUsize::new(2).expect("non-zero fixture limit"),
    );
    assert_eq!(top_two, ["a-roman", "b-japanese"]);
}

#[test]
fn long_complete_reading_does_not_exhaust_optional_spelling_budget() {
    let original = "検索システム設計書改訂版";
    let reading = "kensakushisutemusekkeishokaiteiban";
    let provider = ProviderIdentity::new("fixture", "1", 1).expect("provider identity");
    let item =
        file_item("target", &format!("{original}.md")).representation(RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            reading,
            vec![OriginSpan::new(
                FieldId::new(STEM_FIELD),
                0,
                0..original.len(),
                0..reading.len(),
            )],
            provider,
            Confidence::CERTAIN,
            0,
        ));
    let results = search(
        RustMigemo::from_bytes(compound_dictionary()).expect("fixture dictionary"),
        vec![item],
        reading,
    );

    assert_eq!(results, ["target"]);
}

#[test]
fn repeated_long_vowel_omissions_use_the_shared_spelling_graph() {
    let original = "東京高等学校";
    let reading = "toukyoukoutougakkou";
    let item =
        file_item("target", &format!("{original}.md")).representation(RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            reading,
            vec![OriginSpan::new(
                FieldId::new(STEM_FIELD),
                0,
                0..original.len(),
                0..reading.len(),
            )],
            ProviderIdentity::new("fixture", "1", 1).expect("provider identity"),
            Confidence::CERTAIN,
            0,
        ));
    let results = search(
        RustMigemo::from_bytes(compound_dictionary()).expect("fixture dictionary"),
        vec![item],
        "tokyokotogakko",
    );

    assert_eq!(results, ["target"]);
}

fn search<E>(expander: E, items: Vec<Item>, query: &str) -> Vec<String>
where
    E: JapaneseExpander,
{
    search_with_limit(expander, items, query, EngineConfig::default().result_limit)
}

fn search_with_limit<E>(
    expander: E,
    items: Vec<Item>,
    query: &str,
    result_limit: NonZeroUsize,
) -> Vec<String>
where
    E: JapaneseExpander,
{
    let config = EngineConfig {
        profile: file_profile(),
        result_limit,
        ..EngineConfig::default()
    };
    let engine = Engine::new(config, expander).expect("engine");
    let source = engine.create_source("fixture").expect("source");
    let batch = items
        .into_iter()
        .fold(Batch::new(), |batch, item| batch.upsert(item));
    source.apply_batch(batch).expect("fixture candidates");
    source.set_state(SourceState::Ready).expect("ready");
    let revision = engine.set_query(query).expect("query");
    let deadline = Instant::now() + Duration::from_secs(5);

    let snapshot = loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "search timed out for {query:?}");
        thread::sleep(Duration::from_millis(1));
    };
    let results = snapshot
        .results()
        .iter()
        .map(|result| {
            result
                .item_id()
                .key_utf8()
                .expect("UTF-8 fixture")
                .to_owned()
        })
        .collect();
    engine.shutdown().expect("engine shutdown");
    results
}

fn assert_before(results: &[String], preferred: &str, lower: &str) {
    let position = |id: &str| {
        results
            .iter()
            .position(|candidate| candidate == id)
            .unwrap_or_else(|| panic!("missing {id:?} in {results:?}"))
    };
    assert!(position(preferred) < position(lower));
}

fn contains(results: &[String], expected: &str) -> bool {
    results.iter().any(|candidate| candidate == expected)
}

fn file_profile() -> SearchProfile {
    SearchProfile::default()
        .field_cost(STEM_FIELD, 0)
        .field_cost(NAME_FIELD, 2)
        .field_cost(PATH_FIELD, 8)
        .protect_original_exact(STEM_FIELD)
        .romaji_typo(TypoConfig::default())
        .default_field_cost(8)
}

fn compound_dictionary() -> Vec<u8> {
    compact_dictionary_builder::build(HashMap::from([
        (
            "しょうかき".to_owned(),
            vec!["消化器".to_owned(), "消火器".to_owned()],
        ),
        ("ないか".to_owned(), vec!["内科".to_owned()]),
    ]))
}

fn three_part_dictionary() -> Vec<u8> {
    compact_dictionary_builder::build(HashMap::from([
        ("とうきょう".to_owned(), vec!["東京".to_owned()]),
        ("と".to_owned(), vec!["都".to_owned()]),
        ("ちょう".to_owned(), vec!["庁".to_owned()]),
    ]))
}

fn compound_candidates(with_readings: bool) -> Vec<Item> {
    [
        ("digestive", "消化器内科.txt"),
        ("fire", "消火器内科.txt"),
        ("input-only", "記録/消化器・内科.txt"),
        ("reversed", "内科消化器.txt"),
        ("noise", "s-y-o-k-a-k-i-n-a-i-k-a.txt"),
    ]
    .into_iter()
    .map(|(id, path)| {
        let item = file_item(id, path);
        if with_readings && matches!(id, "digestive" | "fire") {
            let stem = path
                .rsplit('/')
                .next()
                .and_then(|name| name.rsplit_once('.'))
                .map_or(path, |(stem, _)| stem);
            let provider = ProviderIdentity::new("fixture", "1", 1).expect("provider identity");
            ["syoukakinaika", "shoukakinaika"]
                .into_iter()
                .fold(item, |item, reading| {
                    item.representation(RepresentationInput::new(
                        RepresentationKind::ReadingRomaji,
                        reading,
                        vec![OriginSpan::new(
                            FieldId::new(STEM_FIELD),
                            0,
                            0..stem.len(),
                            0..reading.len(),
                        )],
                        provider.clone(),
                        Confidence::CERTAIN,
                        1,
                    ))
                })
        } else {
            item
        }
    })
    .collect()
}

fn file_item(id: &str, path: &str) -> Item {
    let name = path.rsplit('/').next().expect("file name");
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    Item::new(id)
        .field(STEM_FIELD, stem)
        .field(NAME_FIELD, name)
        .field(PATH_FIELD, path)
}
