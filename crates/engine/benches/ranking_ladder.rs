use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Confidence, Coverage, Engine, EngineConfig, FieldId, Item, MatchQuality, OriginSpan,
    ProviderIdentity, RankTier, RepresentationInput, RepresentationKind, RomanKanaExpander,
    SearchProfile, Snapshot, SourceState, TypoConfig,
};
use serde_json::json;

const SCHEMA: &str = "kasane.ranking-ladder.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;
const EXPECTED: &[(&str, RankTier, MatchQuality)] = &[
    (
        "a-original",
        RankTier::ORIGINAL_EXACT,
        MatchQuality::OriginalExact,
    ),
    (
        "b-normalized",
        RankTier::NORMALIZED_EXACT,
        MatchQuality::NormalizedExact,
    ),
    (
        "c-ime-reading",
        RankTier::READING_EXACT,
        MatchQuality::ReadingExact,
    ),
    (
        "d-reading-duplicate",
        RankTier::READING_EXACT,
        MatchQuality::ReadingExact,
    ),
    (
        "e-reading-single",
        RankTier::READING_EXACT,
        MatchQuality::ReadingExact,
    ),
    ("f-alias", RankTier::ALIAS_EXACT, MatchQuality::AliasExact),
    ("g-word", RankTier::WORD, MatchQuality::Word),
    ("h-prefix", RankTier::PREFIX, MatchQuality::Prefix),
    ("i-corrected", RankTier::CORRECTED, MatchQuality::Corrected),
    ("j-path", RankTier::GENERAL, MatchQuality::Subsequence),
];

#[derive(Default)]
struct Aggregate {
    complete_us: Vec<u128>,
    first_original_us: Vec<u128>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_RANKING_LADDER_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_RANKING_LADDER_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + EXPECTED.len(),
            "modes": ["full", "indexed"],
            "query": "tamitti",
        })
    )?;

    let mut cross_mode = None::<Vec<String>>;
    for mode in ["full", "indexed"] {
        let engine = if mode == "indexed" {
            Engine::new_indexed(config(), RomanKanaExpander::standard())?
        } else {
            Engine::new(config(), RomanKanaExpander::standard())?
        };
        register_corpus(&engine, noise)?;
        wait_complete(&engine, engine.set_query("warmup-unmatched")?)?;
        let mut aggregate = Aggregate::default();
        let mut stable = None::<Vec<String>>;

        for sample in 0..samples {
            let started = Instant::now();
            let revision = engine.set_query("tamitti")?;
            let (snapshot, first_original_us) = wait_for_ladder(&engine, revision, started)?;
            let complete_us = started.elapsed().as_micros();
            let keys = validate(&snapshot)?;
            if let Some(expected) = &stable {
                if expected != &keys {
                    return Err(format!("{mode} changed results: {expected:?} != {keys:?}").into());
                }
            } else {
                stable = Some(keys.clone());
            }
            if let Some(expected) = &cross_mode {
                if expected != &keys {
                    return Err(format!("{mode} differs from the other mode").into());
                }
            } else {
                cross_mode = Some(keys.clone());
            }
            aggregate.complete_us.push(complete_us);
            aggregate.first_original_us.push(first_original_us);
            if sample == 0 {
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    json!({
                        "schema": SCHEMA,
                        "type": "ladder",
                        "mode": mode,
                        "top_10_keys": keys,
                        "tiers": snapshot.results().iter().map(|result| result.score().tier().get()).collect::<Vec<_>>(),
                        "costs": snapshot.results().iter().map(|result| result.score().cost()).collect::<Vec<_>>(),
                    })
                )?;
            }
        }

        writeln!(
            io::stdout().lock(),
            "{}",
            json!({
                "schema": SCHEMA,
                "type": "summary",
                "mode": mode,
                "samples": samples,
                "first_original_p50_us": percentile(&mut aggregate.first_original_us, 50),
                "first_original_p95_us": percentile(&mut aggregate.first_original_us, 95),
                "complete_p50_us": percentile(&mut aggregate.complete_us, 50),
                "complete_p95_us": percentile(&mut aggregate.complete_us, 95),
                "ladder_stable_basis_points": 10_000,
                "duplicate_reading_score_equal_basis_points": 10_000,
            })
        )?;
        engine.shutdown()?;
    }
    Ok(())
}

fn config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .field_cost("name", 2)
            .field_cost("parent", 6)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("ranking-ladder")?;
    let reading_provider = ProviderIdentity::new("verified-reading", "fixture-1", 1)?;
    let second_reading_provider = ProviderIdentity::new("verified-reading-2", "fixture-1", 1)?;
    let alias_provider = ProviderIdentity::new("curated-alias", "fixture-1", 1)?;
    let reading = |original: &str, text: &str, provider: ProviderIdentity, cost: u32| {
        RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            text,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..original.len(),
                0..text.len(),
            )],
            provider,
            Confidence::CERTAIN,
            cost,
        )
    };
    let alias = |original: &str, text: &str| {
        RepresentationInput::new(
            RepresentationKind::Alias,
            text,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..original.len(),
                0..text.len(),
            )],
            alias_provider.clone(),
            Confidence::CERTAIN,
            0,
        )
    };
    let duplicate_original = "田美智";
    let single_original = "田美知";
    let corrected_original = "田美津";
    let mut batch = Batch::new()
        .upsert(Item::new("a-original").field("stem", "tamitti"))
        .upsert(Item::new("b-normalized").field("stem", "TAMITTI"))
        .upsert(Item::new("c-ime-reading").field("stem", "たみっち"))
        .upsert(
            Item::new("d-reading-duplicate")
                .field("stem", duplicate_original)
                .representation(reading(
                    duplicate_original,
                    "tamitti",
                    reading_provider.clone(),
                    10,
                ))
                .representation(reading(
                    duplicate_original,
                    "tamitti",
                    second_reading_provider,
                    10,
                )),
        )
        .upsert(
            Item::new("e-reading-single")
                .field("stem", single_original)
                .representation(reading(
                    single_original,
                    "tamitti",
                    reading_provider.clone(),
                    10,
                )),
        )
        .upsert(
            Item::new("f-alias")
                .field("stem", "別名候補")
                .representation(alias("別名候補", "tamitti")),
        )
        .upsert(Item::new("g-word").field("stem", "notes tamitti files"))
        .upsert(Item::new("h-prefix").field("stem", "tamitti-report"))
        .upsert(
            Item::new("i-corrected")
                .field("stem", corrected_original)
                .representation(reading(corrected_original, "tamitto", reading_provider, 0)),
        )
        .upsert(
            Item::new("j-path")
                .field("stem", "noise")
                .field("path", "Library/t-a-m-i-t-t-i/noise.txt"),
        );
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("zznoise{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + EXPECTED.len()
    })?;
    Ok(())
}

fn validate(snapshot: &Snapshot) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let keys = snapshot
        .results()
        .iter()
        .map(|result| {
            result
                .item_id()
                .key_utf8()
                .expect("fixture key is UTF-8")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let expected_keys = EXPECTED.iter().map(|(key, _, _)| *key).collect::<Vec<_>>();
    if keys.iter().map(String::as_str).collect::<Vec<_>>() != expected_keys {
        return Err(format!("ranking ladder changed: {keys:?}").into());
    }
    for (result, (_, tier, quality)) in snapshot.results().iter().zip(EXPECTED) {
        if result.score().tier() != *tier || result.evidence()[0].quality() != *quality {
            return Err(format!(
                "{} has tier {} quality {:?}",
                result.item_id(),
                result.score().tier().get(),
                result.evidence()[0].quality()
            )
            .into());
        }
    }
    if snapshot.results()[3].score() != snapshot.results()[4].score() {
        return Err("duplicating an equal reading path changed the score".into());
    }
    Ok(keys)
}

fn wait_for_ladder(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    started: Instant,
) -> Result<(Snapshot, u128), Box<dyn std::error::Error>> {
    let subscription = engine.subscribe()?;
    let mut first_original_us = None;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_original_us.is_none()
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id().key_utf8() == Some("a-original"))
            {
                first_original_us = Some(started.elapsed().as_micros());
            }
            if snapshot.coverage() == Coverage::Complete {
                return Ok((
                    snapshot,
                    first_original_us.ok_or("complete result omitted original target")?,
                ));
            }
        }
        if subscription
            .recv_timeout(Duration::from_secs(15))?
            .is_none()
        {
            return Err("timed out waiting for ranking ladder".into());
        }
    }
}

fn wait_complete(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
    })
}

fn wait_until(
    engine: &Engine,
    timeout: Duration,
    mut predicate: impl FnMut(&Snapshot) -> bool,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let subscription = engine.subscribe()?;
    let started = Instant::now();
    loop {
        let snapshot = engine.latest_snapshot()?;
        if predicate(&snapshot) {
            return Ok(snapshot);
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .ok_or("timed out waiting for Snapshot")?;
        if subscription.recv_timeout(remaining)?.is_none() {
            return Err("timed out waiting for Snapshot".into());
        }
    }
}

fn env_usize(name: &str, default: usize) -> Result<usize, Box<dyn std::error::Error>> {
    match std::env::var(name) {
        Ok(value) => {
            let parsed = value.parse::<usize>()?;
            if parsed == 0 {
                return Err(format!("{name} must be greater than zero").into());
            }
            Ok(parsed)
        }
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

fn percentile(values: &mut [u128], percentile: usize) -> u128 {
    values.sort_unstable();
    let index = (values.len() - 1) * percentile / 100;
    values[index]
}
