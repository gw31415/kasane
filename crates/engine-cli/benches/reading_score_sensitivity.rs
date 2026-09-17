//! Sensitivity probe for the sample provider's uncalibrated confidence/costs.
//! This intentionally does not select a statistically optimal profile.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateText, Coverage, Engine, EngineConfig, FieldId, Item, RepresentationProvider,
    RomanKanaExpander, SearchProfile, Snapshot, SourceState,
};
use serde_json::json;

const SCHEMA: &str = "kasane.reading-score-sensitivity.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Default)]
struct Aggregate {
    complete_us: Vec<u128>,
    short_rank_zero: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_READING_SCORE_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_READING_SCORE_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 4,
            "modes": ["current_uncalibrated", "flat_control"],
            "query": "naika",
            "judgement": "the shorter whole-value reading is the labelled target; this synthetic label is not population calibration",
        })
    )?;

    for mode in ["current_uncalibrated", "flat_control"] {
        let score_profile = if mode == "flat_control" {
            reading::ReadingScoreProfile::uniform(100, 0)
        } else {
            reading::ReadingScoreProfile::default()
        };
        let provider = reading::JapaneseReadingProvider::with_score_profile(score_profile)
            .map_err(io::Error::other)?;
        let engine = Engine::new_indexed(config(), RomanKanaExpander::standard())?;
        register_corpus(&engine, &provider, noise)?;
        wait_complete(&engine, engine.set_query("warmup-unmatched")?)?;
        let mut aggregate = Aggregate::default();
        let mut stable = None::<Vec<String>>;

        for sample in 0..samples {
            let started = Instant::now();
            let snapshot = wait_complete(&engine, engine.set_query("naika")?)?;
            let complete_us = started.elapsed().as_micros();
            let keys = snapshot
                .results()
                .iter()
                .take(4)
                .map(|result| result.item_id().key_utf8().expect("fixture key").to_owned())
                .collect::<Vec<_>>();
            if let Some(expected) = &stable {
                if expected != &keys {
                    return Err(format!("{mode} changed ranking: {expected:?} != {keys:?}").into());
                }
            } else {
                stable = Some(keys.clone());
            }
            let short_rank = keys.iter().position(|key| key == "z-short");
            if short_rank.is_none() {
                return Err(format!("{mode} lost the labelled whole-value target").into());
            }
            if mode == "current_uncalibrated" && short_rank != Some(0) {
                return Err("current profile no longer prefers the full reading".into());
            }
            if mode == "flat_control" && short_rank == Some(0) {
                return Err("flat control did not expose score sensitivity".into());
            }
            aggregate.complete_us.push(complete_us);
            aggregate.short_rank_zero += usize::from(short_rank == Some(0));
            if sample == 0 {
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    json!({
                        "schema": SCHEMA,
                        "type": "ranking",
                        "mode": mode,
                        "provider_version": provider.identity().version(),
                        "top_keys": keys,
                        "tiers": snapshot.results().iter().take(4).map(|result| result.score().tier().get()).collect::<Vec<_>>(),
                        "costs": snapshot.results().iter().take(4).map(|result| result.score().cost()).collect::<Vec<_>>(),
                        "short_target_rank": short_rank,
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
                "short_rank_zero_basis_points": basis_points(aggregate.short_rank_zero, samples),
                "complete_p50_us": percentile(&mut aggregate.complete_us, 50),
                "complete_p95_us": percentile(&mut aggregate.complete_us, 95),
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
            .protect_original_exact("stem"),
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(
    engine: &Engine,
    provider: &reading::JapaneseReadingProvider,
    noise: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("reading-score")?;
    let field = FieldId::new("stem");
    let mut batch = Batch::new();
    for (key, stem) in [
        ("a-compound", "消化器内科"),
        ("b-department", "循環器内科"),
        ("c-another", "呼吸器内科"),
        ("z-short", "内科"),
    ] {
        let representations = provider.representations(CandidateText::new(&field, 0, stem))?;
        let mut item = Item::new(key).field("stem", stem);
        for representation in representations {
            item = item.representation(representation);
        }
        batch = batch.upsert(item);
    }
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("zznoise{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + 4
    })?;
    Ok(())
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

fn basis_points(numerator: usize, denominator: usize) -> usize {
    numerator.saturating_mul(10_000) / denominator.max(1)
}
