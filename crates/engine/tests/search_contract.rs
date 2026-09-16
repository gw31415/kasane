use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Confidence, Coverage, Engine, EngineConfig, Expansion, ExpansionError, FieldId,
    InterpretationKind, Item, JapaneseExpander, LiteralOnly, MatchQuality, OriginSpan,
    ProviderIdentity, RankTier, ReadingVariants, RepresentationInput, RepresentationKind,
    RomanKanaExpander, SearchProfile, Snapshot, TransformationReason,
};

fn complete(engine: &Engine, query: &str) -> Snapshot {
    let revision = engine.set_query(query).expect("query");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "query {query:?} timed out");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn ime_n_apostrophe_matches_a_different_reading_than_unseparated_ni() {
    let engine = Engine::new(EngineConfig::default(), RomanKanaExpander::standard())
        .expect("dictionary-free IME engine");
    let source = engine.create_source("fixture").expect("source");
    let provider = ProviderIdentity::new("curated-kana", "1", 1).expect("identity");
    for (key, original, kana) in [("kan-i", "簡易", "かんい"), ("kani", "蟹", "かに")] {
        source
            .upsert(Item::new(key).field("stem", original).representation(
                RepresentationInput::new(
                    RepresentationKind::ReadingKana,
                    kana,
                    vec![OriginSpan::new(
                        FieldId::new("stem"),
                        0,
                        0..original.len(),
                        0..kana.len(),
                    )],
                    provider.clone(),
                    Confidence::CERTAIN,
                    0,
                ),
            ))
            .expect("reading fixture");
    }
    for (query, expected) in [("kan'i", "kan-i"), ("kani", "kani")] {
        let snapshot = complete(&engine, query);
        assert_eq!(snapshot.results().len(), 1, "query {query}");
        assert_eq!(snapshot.results()[0].item_id().key_utf8(), Some(expected));
        assert_eq!(
            snapshot.results()[0].evidence()[0].representation_kind(),
            Some(RepresentationKind::ReadingKana)
        );
    }
    engine.shutdown().expect("shutdown");
}

#[test]
fn pending_n_prediction_is_replaced_when_the_next_key_resolves_the_reading() {
    let engine = Engine::new(EngineConfig::default(), RomanKanaExpander::standard())
        .expect("dictionary-free IME engine");
    let source = engine.create_source("fixture").expect("source");
    let provider = ProviderIdentity::new("curated-kana", "1", 1).expect("identity");
    for (key, original, kana) in [("kan", "勘", "かん"), ("kani", "蟹", "かに")] {
        source
            .upsert(Item::new(key).field("stem", original).representation(
                RepresentationInput::new(
                    RepresentationKind::ReadingKana,
                    kana,
                    vec![OriginSpan::new(
                        FieldId::new("stem"),
                        0,
                        0..original.len(),
                        0..kana.len(),
                    )],
                    provider.clone(),
                    Confidence::CERTAIN,
                    0,
                ),
            ))
            .expect("reading fixture");
    }

    let pending = complete(&engine, "kan");
    assert_eq!(pending.results()[0].item_id().key_utf8(), Some("kan"));
    let predicted = pending
        .results()
        .iter()
        .find(|result| result.item_id().key_utf8() == Some("kani"))
        .expect("pending n predicts the ni continuation");
    assert_eq!(predicted.score().tier(), RankTier::GENERAL);
    assert_eq!(predicted.evidence()[0].quality(), MatchQuality::Prefix);
    assert!(
        predicted.evidence()[0]
            .reasons()
            .contains(&TransformationReason::Prediction)
    );

    let revision = engine
        .submit_query("kani")
        .expect("submit resolved query")
        .wait()
        .expect("compile resolved query");
    let deadline = Instant::now() + Duration::from_secs(3);
    let resolved = loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "resolved query timed out");
        thread::sleep(Duration::from_millis(1));
    };
    assert!(resolved.query_revision() > pending.query_revision());
    assert_eq!(resolved.results().len(), 1);
    assert_eq!(resolved.results()[0].item_id().key_utf8(), Some("kani"));
    assert_eq!(
        resolved.results()[0].score().tier(),
        RankTier::READING_EXACT
    );
    assert!(
        !resolved.results()[0].evidence()[0]
            .reasons()
            .contains(&TransformationReason::Prediction)
    );
    engine.shutdown().expect("shutdown");
}

#[test]
fn standalone_long_vowel_path_promotes_a_dense_candidate_reading() {
    for (variants, expected_tier, long_vowel_reason) in [
        (ReadingVariants::NONE, RankTier::GENERAL, false),
        (ReadingVariants::COMMON, RankTier::READING_EXACT, true),
    ] {
        let engine = Engine::new(
            EngineConfig::default(),
            RomanKanaExpander::standard().with_reading_variants(variants),
        )
        .expect("standalone engine");
        let source = engine.create_source("fixture").expect("source");
        let original = "消化器";
        let reading = "しょうかき";
        source
            .upsert(Item::new("target").field("stem", original).representation(
                RepresentationInput::new(
                    RepresentationKind::ReadingKana,
                    reading,
                    vec![OriginSpan::new(
                        FieldId::new("stem"),
                        0,
                        0..original.len(),
                        0..reading.len(),
                    )],
                    ProviderIdentity::new("curated-kana", "1", 1).expect("identity"),
                    Confidence::CERTAIN,
                    0,
                ),
            ))
            .expect("target reading");
        let snapshot = complete(&engine, "syokaki");
        let result = &snapshot.results()[0];
        assert_eq!(result.item_id().key_utf8(), Some("target"));
        assert_eq!(result.score().tier(), expected_tier);
        assert_eq!(
            result.evidence()[0]
                .reasons()
                .contains(&TransformationReason::LongVowel),
            long_vowel_reason
        );
        engine.shutdown().expect("shutdown");
    }
}

#[test]
fn kana_long_mark_path_prefers_biiru_without_equating_it_to_biru() {
    let engine = Engine::new(EngineConfig::default(), RomanKanaExpander::standard())
        .expect("standalone engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .apply_batch(
            Batch::new()
                .upsert(Item::new("building").field("stem", "ビル"))
                .upsert(Item::new("beer").field("stem", "ビール")),
        )
        .expect("long-vowel fixtures");

    let short = complete(&engine, "biru");
    assert_eq!(short.results()[0].item_id().key_utf8(), Some("building"));
    let beer_from_short = short
        .results()
        .iter()
        .find(|result| result.item_id().key_utf8() == Some("beer"))
        .expect("ordinary fuzzy matching may retain the wider candidate");
    assert_eq!(beer_from_short.score().tier(), RankTier::GENERAL);
    assert!(
        !beer_from_short.evidence()[0]
            .reasons()
            .contains(&TransformationReason::LongVowel)
    );

    let written_long = complete(&engine, "biiru");
    assert_eq!(written_long.results()[0].item_id().key_utf8(), Some("beer"));
    assert_eq!(
        written_long.results()[0].score().tier(),
        RankTier::READING_EXACT
    );
    assert!(
        written_long.results()[0].evidence()[0]
            .reasons()
            .contains(&TransformationReason::LongVowel)
    );
    engine.shutdown().expect("shutdown");

    let exact_only = Engine::new(
        EngineConfig::default(),
        RomanKanaExpander::standard().with_reading_variants(ReadingVariants::NONE),
    )
    .expect("exact-only engine");
    exact_only
        .create_source("fixture")
        .expect("source")
        .upsert(Item::new("beer").field("stem", "ビール"))
        .expect("beer fixture");
    assert!(complete(&exact_only, "biiru").results().is_empty());
    exact_only.shutdown().expect("shutdown");
}

#[test]
fn mora_variants_rescue_omitted_sokuon_and_large_yoon_without_beating_exact_readings() {
    let provider = ProviderIdentity::new("curated-kana", "1", 1).expect("identity");
    let reading = |original: &'static str, kana: &'static str| {
        RepresentationInput::new(
            RepresentationKind::ReadingKana,
            kana,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..original.len(),
                0..kana.len(),
            )],
            provider.clone(),
            Confidence::CERTAIN,
            0,
        )
    };
    let config = EngineConfig {
        profile: SearchProfile::default().protect_original_exact("stem"),
        ..EngineConfig::default()
    };
    let engine = Engine::new(config, RomanKanaExpander::standard()).expect("standalone engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .apply_batch(
            Batch::new()
                .upsert(Item::new("literal-gakou").field("stem", "gakou"))
                .upsert(Item::new("plain-gakou").field("stem", "がこう"))
                .upsert(
                    Item::new("school")
                        .field("stem", "学校")
                        .representation(reading("学校", "がっこう")),
                )
                .upsert(Item::new("literal-shiyou").field("stem", "shiyou"))
                .upsert(Item::new("plain-shiyou").field("stem", "しよう"))
                .upsert(
                    Item::new("prize")
                        .field("stem", "賞")
                        .representation(reading("賞", "しょう")),
                ),
        )
        .expect("mora fixtures");

    let sokuon = complete(&engine, "gakou");
    assert_eq!(
        sokuon.results()[0].item_id().key_utf8(),
        Some("literal-gakou")
    );
    assert_eq!(sokuon.results()[0].score().tier(), RankTier::ORIGINAL_EXACT);
    let plain_gakou = sokuon
        .results()
        .iter()
        .position(|result| result.item_id().key_utf8() == Some("plain-gakou"))
        .expect("exact kana reading");
    let school_rank = sokuon
        .results()
        .iter()
        .position(|result| result.item_id().key_utf8() == Some("school"))
        .expect("missing sokuon reaches the school reading");
    assert!(plain_gakou < school_rank);
    let school = &sokuon.results()[school_rank];
    assert_eq!(school.score().tier(), RankTier::READING_EXACT);
    assert!(
        school.evidence()[0]
            .reasons()
            .contains(&TransformationReason::Sokuon)
    );

    let yoon = complete(&engine, "shiyou");
    assert_eq!(
        yoon.results()[0].item_id().key_utf8(),
        Some("literal-shiyou")
    );
    assert_eq!(yoon.results()[0].score().tier(), RankTier::ORIGINAL_EXACT);
    let plain_shiyou = yoon
        .results()
        .iter()
        .position(|result| result.item_id().key_utf8() == Some("plain-shiyou"))
        .expect("exact large-kana reading");
    let prize_rank = yoon
        .results()
        .iter()
        .position(|result| result.item_id().key_utf8() == Some("prize"))
        .expect("large yoon reaches the small-kana reading");
    assert!(plain_shiyou < prize_rank);
    let prize = &yoon.results()[prize_rank];
    assert_eq!(prize.score().tier(), RankTier::READING_EXACT);
    assert!(
        prize.evidence()[0]
            .reasons()
            .contains(&TransformationReason::SmallKana)
    );
    engine.shutdown().expect("shutdown");

    let strict = Engine::new(
        EngineConfig::default(),
        RomanKanaExpander::standard().with_reading_variants(ReadingVariants::NONE),
    )
    .expect("strict engine");
    strict
        .create_source("fixture")
        .expect("source")
        .upsert(
            Item::new("school")
                .field("stem", "学校")
                .representation(reading("学校", "がっこう")),
        )
        .expect("strict fixture");
    let broad = complete(&strict, "gakou");
    assert_eq!(broad.results()[0].score().tier(), RankTier::GENERAL);
    assert!(
        !broad.results()[0].evidence()[0]
            .reasons()
            .contains(&TransformationReason::Sokuon)
    );
    strict.shutdown().expect("shutdown");
}

#[derive(Debug)]
struct MixedAsciiAlias;

impl JapaneseExpander for MixedAsciiAlias {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        if term == "alias消化器nka" {
            emit(
                Expansion::owned("消化器nka".to_owned(), InterpretationKind::DictionaryExact)
                    .additional_cost(10),
            );
        }
        Ok(())
    }
}

#[test]
fn an_input_side_ascii_alias_must_not_be_pruned_by_the_candidate_key_filter() {
    let original = "消化器内科";
    let key = "shoukakinaika";
    let source_cut = "消化器".len();
    let key_cut = "shoukaki".len();
    let field = FieldId::new("stem");
    let representation = RepresentationInput::new(
        RepresentationKind::ReadingRomaji,
        key,
        vec![
            OriginSpan::new(field.clone(), 0, 0..source_cut, 0..key_cut),
            OriginSpan::new(field, 0, source_cut..original.len(), key_cut..key.len()),
        ],
        ProviderIdentity::new("curated-key", "1", 1).expect("identity"),
        Confidence::CERTAIN,
        250,
    );
    let engine = Engine::new(EngineConfig::default(), MixedAsciiAlias).expect("engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .upsert(
            Item::new("target")
                .field("stem", original)
                .representation(representation),
        )
        .expect("manual key candidate");
    let snapshot = complete(&engine, "alias消化器nka");
    assert_eq!(snapshot.results()[0].item_id().key_utf8(), Some("target"));
    let evidence = &snapshot.results()[0].evidence()[0];
    assert_eq!(evidence.quality(), MatchQuality::MixedReading);
    assert_eq!(
        evidence.representation_kind(),
        Some(RepresentationKind::ReadingRomaji)
    );
    let full_original = 0..original.len();
    assert_eq!(
        evidence.original_ranges(),
        std::slice::from_ref(&full_original)
    );
    engine.shutdown().expect("shutdown");
}

#[test]
fn numeric_and_symbol_terms_require_a_contiguous_literal_value() {
    let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .apply_batch(
            Batch::new()
                .upsert(Item::new("2mg").field("stem", "2mg"))
                .upsert(Item::new("20mg").field("stem", "20mg"))
                .upsert(Item::new("v1.2").field("stem", "v1.2"))
                .upsert(Item::new("v1.3").field("stem", "v1.3"))
                .upsert(Item::new("C").field("stem", "C"))
                .upsert(Item::new("C++").field("stem", "C++")),
        )
        .expect("fixture");
    for (query, wanted, prohibited) in [
        ("2mg", "2mg", "20mg"),
        ("20mg", "20mg", "2mg"),
        ("v1.2", "v1.2", "v1.3"),
        ("C++", "C++", "C"),
    ] {
        let snapshot = complete(&engine, query);
        let keys = snapshot
            .results()
            .iter()
            .map(|result| result.item_id().key_utf8().expect("fixture key"))
            .collect::<Vec<_>>();
        assert!(keys.contains(&wanted), "{query:?}: {keys:?}");
        assert!(!keys.contains(&prohibited), "{query:?}: {keys:?}");
        let evidence = snapshot.results()[0].evidence();
        assert_eq!(evidence[0].query_term(), query);
        assert_eq!(evidence[0].reasons(), [TransformationReason::Literal]);
        assert!(evidence[0].typo_steps().is_empty());
    }
    engine.shutdown().expect("shutdown");
}

#[test]
fn original_exact_tier_precedes_normalized_unicode_match_and_keeps_grapheme_range() {
    let config = EngineConfig {
        profile: SearchProfile::default().protect_original_exact("stem"),
        ..EngineConfig::default()
    };
    let engine = Engine::new(config, LiteralOnly).expect("engine");
    let source = engine.create_source("fixture").expect("source");
    source
        .apply_batch(
            Batch::new()
                .upsert(Item::new("nfd").field("stem", "e\u{301}"))
                .upsert(Item::new("nfc").field("stem", "é")),
        )
        .expect("Unicode candidates");

    for (query, preferred) in [("é", "nfc"), ("e\u{301}", "nfd")] {
        let snapshot = complete(&engine, query);
        assert_eq!(snapshot.results()[0].item_id().key_utf8(), Some(preferred));
        assert_eq!(
            snapshot.results()[0].score().tier(),
            RankTier::ORIGINAL_EXACT
        );
        assert_eq!(
            snapshot.results()[0].evidence()[0].quality(),
            MatchQuality::OriginalExact
        );
        let alternate = &snapshot.results()[1];
        assert_eq!(alternate.score().tier(), RankTier::NORMALIZED_EXACT);
        let span = alternate.evidence()[0].original_ranges();
        let expected_range = 0..alternate.field_value("stem", 0).expect("value").len();
        assert_eq!(span, std::slice::from_ref(&expected_range));
        assert_eq!(snapshot.versions().corpus(), snapshot.store_revision());
    }
    engine.shutdown().expect("shutdown");
}
