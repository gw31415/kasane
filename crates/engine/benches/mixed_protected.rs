use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, Snapshot, SourceState,
};
use serde_json::json;

const SCHEMA: &str = "kasane.mixed-protected.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;
const FIXED: usize = 10;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_MIXED_PROTECTED_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_MIXED_PROTECTED_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + FIXED,
            "modes": ["full", "indexed"],
            "strict_query": "rpt2026",
            "naive_split_control": "rpt 2026",
        })
    )?;

    let mut cross_mode = None::<(Vec<String>, Vec<String>)>;
    for mode in ["full", "indexed"] {
        let engine = if mode == "indexed" {
            Engine::new_indexed(config(), LiteralOnly)?
        } else {
            Engine::new(config(), LiteralOnly)?
        };
        register_corpus(&engine, noise)?;
        wait_complete(&engine, engine.set_query("warmup-unmatched")?)?;
        let mut strict_us = Vec::new();
        let mut split_us = Vec::new();
        let mut stable = None::<(Vec<String>, Vec<String>)>;

        for _ in 0..samples {
            let started = Instant::now();
            let strict = wait_complete(&engine, engine.set_query("rpt2026")?)?;
            strict_us.push(started.elapsed().as_micros());
            let strict_keys = keys(&strict);
            if strict_keys.iter().any(|key| key == "target") {
                return Err("strict mixed term unexpectedly became fuzzy".into());
            }

            let started = Instant::now();
            let split = wait_complete(&engine, engine.set_query("rpt 2026")?)?;
            split_us.push(started.elapsed().as_micros());
            let split_keys = keys(&split);
            for key in ["target", "wrong-order", "cross-field", "numeric-near"] {
                if !split_keys.iter().any(|known| known == key) {
                    return Err(format!("naive split did not expose {key}: {split_keys:?}").into());
                }
            }
            let current = (strict_keys, split_keys);
            if let Some(expected) = &stable {
                if expected != &current {
                    return Err(format!("{mode} result set changed").into());
                }
            } else {
                stable = Some(current.clone());
            }
            if let Some(expected) = &cross_mode {
                if expected != &current {
                    return Err(format!("{mode} differs from the other mode").into());
                }
            } else {
                cross_mode = Some(current);
            }

            validate_guard(&engine, "2mg", "2mg", "20mg")?;
            validate_guard(&engine, "v1.2", "v1.2", "v1.3")?;
            validate_guard(&engine, "C++", "C++", "C")?;
        }

        let (strict_keys, split_keys) = stable.expect("at least one sample");
        writeln!(
            io::stdout().lock(),
            "{}",
            json!({
                "schema": SCHEMA,
                "type": "summary",
                "mode": mode,
                "samples": samples,
                "strict_keys": strict_keys,
                "naive_split_keys": split_keys,
                "strict_complete_p50_us": percentile(&mut strict_us, 50),
                "strict_complete_p95_us": percentile(&mut strict_us, 95),
                "split_complete_p50_us": percentile(&mut split_us, 50),
                "split_complete_p95_us": percentile(&mut split_us, 95),
                "guard_violations": 0,
            })
        )?;
        engine.shutdown()?;
    }
    Ok(())
}

fn config() -> EngineConfig {
    EngineConfig {
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("mixed-protected")?;
    let mut batch = Batch::new()
        .upsert(Item::new("target").field("stem", "report2026"))
        .upsert(Item::new("wrong-order").field("stem", "2026report"))
        .upsert(
            Item::new("cross-field")
                .field("stem", "report")
                .field("parent", "2026"),
        )
        .upsert(Item::new("numeric-near").field("stem", "report20260"))
        .upsert(Item::new("2mg").field("stem", "2mg"))
        .upsert(Item::new("20mg").field("stem", "20mg"))
        .upsert(Item::new("v1.2").field("stem", "v1.2"))
        .upsert(Item::new("v1.3").field("stem", "v1.3"))
        .upsert(Item::new("C").field("stem", "C"))
        .upsert(Item::new("C++").field("stem", "C++"));
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("zznoise{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + FIXED
    })?;
    Ok(())
}

fn validate_guard(
    engine: &Engine,
    query: &str,
    wanted: &str,
    prohibited: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let snapshot = wait_complete(engine, engine.set_query(query)?)?;
    let keys = keys(&snapshot);
    if !keys.iter().any(|key| key == wanted) || keys.iter().any(|key| key == prohibited) {
        return Err(format!("guard {query}: {keys:?}").into());
    }
    Ok(())
}

fn keys(snapshot: &Snapshot) -> Vec<String> {
    snapshot
        .results()
        .iter()
        .map(|result| result.item_id().key_utf8().expect("fixture key").to_owned())
        .collect()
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
