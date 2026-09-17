use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, Snapshot, SourceState, StoreLimits,
};
use serde_json::json;

const SCHEMA: &str = "kasane.query-extension-priority.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 10_000;
const TARGET: &str = "zz-target";

#[derive(Default)]
struct Timings {
    first_target_us: Vec<u128>,
    complete_us: Vec<u128>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_QUERY_REUSE_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_QUERY_REUSE_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 1,
            "prefix": "needle",
            "extension": "needlemark",
            "priority_limit": 64,
        })
    )?;

    let mut expected_complete = None::<Vec<String>>;
    for indexed in [false, true] {
        for reuse in [false, true] {
            let mode = if indexed { "indexed" } else { "full" };
            let engine = if indexed {
                Engine::new_indexed(config(reuse, noise), LiteralOnly)?
            } else {
                Engine::new(config(reuse, noise), LiteralOnly)?
            };
            register_corpus(&engine, noise)?;
            let mut timings = Timings::default();
            let mut observed_reuse_items = None;
            for _ in 0..samples {
                let prefix = engine.set_query("needle")?;
                wait_complete(&engine, prefix)?;

                let started = Instant::now();
                let extension = engine.set_query("needlemark")?;
                let (snapshot, first_target_us) =
                    wait_for_target_and_complete(&engine, extension, started)?;
                timings.first_target_us.push(first_target_us);
                timings.complete_us.push(started.elapsed().as_micros());
                observed_reuse_items = Some(snapshot.diagnostics().query_extension_priority_items);
                let keys = snapshot
                    .results()
                    .iter()
                    .map(|result| {
                        result
                            .item_id()
                            .key_utf8()
                            .expect("UTF-8 fixture key")
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                if keys != [TARGET] {
                    return Err(format!("unexpected complete results: {keys:?}").into());
                }
                if let Some(expected) = &expected_complete {
                    if expected != &keys {
                        return Err("complete result changed across modes".into());
                    }
                } else {
                    expected_complete = Some(keys);
                }
            }
            let expected_reuse = usize::from(reuse);
            if observed_reuse_items != Some(expected_reuse) {
                return Err(format!(
                    "{mode} reuse={reuse} scheduled {observed_reuse_items:?}, expected {expected_reuse}"
                )
                .into());
            }
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "reuse": reuse,
                    "samples": samples,
                    "query_extension_priority_items": observed_reuse_items,
                    "first_target_p50_us": percentile(&mut timings.first_target_us, 50),
                    "first_target_p95_us": percentile(&mut timings.first_target_us, 95),
                    "complete_p50_us": percentile(&mut timings.complete_us, 50),
                    "complete_p95_us": percentile(&mut timings.complete_us, 95),
                })
            )?;
            engine.shutdown()?;
        }
    }
    Ok(())
}

fn config(reuse: bool, noise: usize) -> EngineConfig {
    EngineConfig {
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(256).expect("non-zero"),
        query_extension_priority_limit: if reuse { 64 } else { 0 },
        store_limits: StoreLimits {
            max_batch_mutations: noise.saturating_add(1),
            ..StoreLimits::default()
        },
        ..EngineConfig::default()
    }
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("query-extension-priority")?;
    let mut batch = Batch::new();
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("unrelated-{index:05}")),
        );
    }
    batch = batch.upsert(Item::new(TARGET).field("stem", "needlemark"));
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + 1
    })?;
    Ok(())
}

fn wait_for_target_and_complete(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    started: Instant,
) -> Result<(Snapshot, u128), Box<dyn std::error::Error>> {
    let subscription = engine.subscribe()?;
    let mut first_target_us = None;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_target_us.is_none()
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id().key_utf8() == Some(TARGET))
            {
                first_target_us = Some(started.elapsed().as_micros());
            }
            if snapshot.coverage() == Coverage::Complete {
                return Ok((
                    snapshot,
                    first_target_us.ok_or("complete result omitted target")?,
                ));
            }
        }
        if subscription
            .recv_timeout(Duration::from_secs(15))?
            .is_none()
        {
            return Err("timed out waiting for query extension".into());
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
