use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, MatchQuality, SearchProfile,
    Snapshot, SourceState,
};
use serde_json::json;

const SCHEMA: &str = "kasane.file-fields.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;
const TASKS: &[(&str, &str, &str, &str, MatchQuality)] = &[
    (
        "stem-exact",
        "readme",
        "stem",
        "stem",
        MatchQuality::OriginalExact,
    ),
    (
        "compound-extension",
        "tar.gz",
        "extension",
        "extension",
        MatchQuality::NormalizedExact,
    ),
    (
        "acronym-boundary",
        "server",
        "acronym",
        "stem",
        MatchQuality::Word,
    ),
    (
        "snake-boundary",
        "config",
        "snake",
        "stem",
        MatchQuality::Word,
    ),
    (
        "path-abbreviation",
        "smt",
        "path",
        "path",
        MatchQuality::Subsequence,
    ),
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_FILE_FIELDS_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_FILE_FIELDS_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + TASKS.len(),
            "modes": ["full", "indexed"],
        })
    )?;

    let mut cross_mode = None::<Vec<(String, u8, u32, String, String)>>;
    for mode in ["full", "indexed"] {
        let engine = if mode == "indexed" {
            Engine::new_indexed(config(), LiteralOnly)?
        } else {
            Engine::new(config(), LiteralOnly)?
        };
        register_corpus(&engine, noise)?;
        wait_complete(&engine, engine.set_query("warmup-unmatched")?)?;
        let mut complete_us = Vec::new();
        let mut stable = None::<Vec<(String, u8, u32, String, String)>>;

        for _ in 0..samples {
            let mut observations = Vec::new();
            for &(task, query, expected_key, field, quality) in TASKS {
                let started = Instant::now();
                let snapshot = wait_complete(&engine, engine.set_query(query)?)?;
                complete_us.push(started.elapsed().as_micros());
                let rank = snapshot
                    .results()
                    .iter()
                    .position(|result| result.item_id().key_utf8() == Some(expected_key))
                    .ok_or_else(|| format!("{mode} lost {expected_key} for {query}"))?;
                let result = &snapshot.results()[rank];
                let evidence = result
                    .evidence()
                    .iter()
                    .find(|evidence| evidence.field_id().as_str() == field)
                    .ok_or_else(|| format!("{expected_key} did not use {field}"))?;
                if evidence.quality() != quality {
                    return Err(format!(
                        "{expected_key} quality {:?} != {quality:?}",
                        evidence.quality()
                    )
                    .into());
                }
                if query != "smt" && rank != 0 {
                    return Err(format!("{expected_key} ranked {rank} for {query}").into());
                }
                observations.push((
                    task.to_owned(),
                    result.score().tier().get(),
                    result.score().cost(),
                    field.to_owned(),
                    format!("{quality:?}"),
                ));
            }
            if let Some(expected) = &stable {
                if expected != &observations {
                    return Err(format!("{mode} observations changed").into());
                }
            } else {
                stable = Some(observations.clone());
            }
            if let Some(expected) = &cross_mode {
                if expected != &observations {
                    return Err(format!("{mode} differs from the other mode").into());
                }
            } else {
                cross_mode = Some(observations);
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
                "task_samples": complete_us.len(),
                "complete_p50_us": percentile(&mut complete_us, 50),
                "complete_p95_us": percentile(&mut complete_us, 95),
                "observations": stable,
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
            .field_cost("extension", 4)
            .field_cost("parent", 6)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("file-fields")?;
    let mut batch = Batch::new()
        .upsert(
            Item::new("stem")
                .field("stem", "readme")
                .field("name", "readme.txt")
                .field_values("extension", ["txt"])
                .field("path", "docs/readme.txt"),
        )
        .upsert(
            Item::new("extension")
                .field("stem", "archive.tar")
                .field("name", "archive.tar.gz")
                .field_values("extension", ["gz", "tar.gz"])
                .field("path", "dist/archive.tar.gz"),
        )
        .upsert(
            Item::new("acronym")
                .field("stem", "HTTPServer")
                .field("name", "HTTPServer.rs")
                .field("path", "src/HTTPServer.rs"),
        )
        .upsert(
            Item::new("snake")
                .field("stem", "http_config")
                .field("name", "http_config.rs")
                .field("path", "src/http_config.rs"),
        )
        .upsert(
            Item::new("path")
                .field("stem", "report")
                .field("name", "report.txt")
                .field("path", "src/module/report.txt"),
        );
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}"))
                .field("stem", format!("zznoise{index:05}"))
                .field("path", format!("noise/{index:05}.bin")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + TASKS.len()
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
