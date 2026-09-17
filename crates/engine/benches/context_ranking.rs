use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateEvaluation, Coverage, Engine, EngineConfig, Item, ItemId, LiteralOnly,
    SearchProfile, Snapshot, SourceState,
};
use serde_json::json;

const SCHEMA: &str = "kasane.context-ranking.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target_key: &'static str,
    expected_rank: usize,
}

const TASKS: &[Task] = &[
    Task {
        name: "no_signal",
        query: "baseline",
        target_key: "zz-baseline-target",
        expected_rank: DEFAULT_NOISE,
    },
    Task {
        name: "usage_signal",
        query: "usage",
        target_key: "zz-usage-target",
        expected_rank: 0,
    },
    Task {
        name: "directory_signal",
        query: "directory",
        target_key: "zz-directory-target",
        expected_rank: 0,
    },
    Task {
        name: "tier_guard",
        query: "guard",
        target_key: "zz-guard-exact",
        expected_rank: 0,
    },
    Task {
        name: "numeric_guard",
        query: "2mg",
        target_key: "zz-2mg-exact",
        expected_rank: 0,
    },
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_CONTEXT_RANKING_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_CONTEXT_RANKING_NOISE", DEFAULT_NOISE)?;
    if noise != DEFAULT_NOISE {
        return Err(format!(
            "KASANE_CONTEXT_RANKING_NOISE must remain {DEFAULT_NOISE} for the fixed rank contract"
        )
        .into());
    }

    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 7,
            "modes": ["full", "indexed"],
            "signal": "synthetic caller-provided rank_hint",
            "production_cli_signal": false,
        })
    )?;

    for mode in ["full", "indexed"] {
        let engine = if mode == "indexed" {
            Engine::new_indexed(config(), LiteralOnly)?
        } else {
            Engine::new(config(), LiteralOnly)?
        };
        let source = engine.create_source("context-ranking")?;
        register_corpus(&source, noise)?;
        wait_until(&engine, Duration::from_secs(15), |snapshot| {
            snapshot.known_items() == noise + 7
        })?;

        for task in TASKS {
            let mut complete_us = Vec::with_capacity(samples);
            for _ in 0..samples {
                let started = Instant::now();
                let revision = engine.set_query(task.query)?;
                let snapshot = wait_until(&engine, Duration::from_secs(15), |snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                })?;
                complete_us.push(started.elapsed().as_micros());
                let target = ItemId::new(source.id().clone(), task.target_key);
                let diagnostic = engine.diagnose_candidate(&target, revision)?;
                let rank = match diagnostic.evaluation {
                    CandidateEvaluation::Matched {
                        rank: Some(rank), ..
                    } => rank,
                    other => {
                        return Err(format!(
                            "{} target was not ranked in {mode}: {other:?}",
                            task.name
                        )
                        .into());
                    }
                };
                if rank != task.expected_rank {
                    return Err(format!(
                        "{} target rank changed in {mode}: {rank} != {}",
                        task.name, task.expected_rank
                    )
                    .into());
                }
                validate_guards(&engine, &source, task, revision, &snapshot)?;
            }
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "task": task.name,
                    "samples": samples,
                    "target_rank": task.expected_rank,
                    "complete_p50_us": percentile(&mut complete_us, 50),
                    "complete_p95_us": percentile(&mut complete_us, 95),
                })
            )?;
        }
        engine.shutdown()?;
    }
    Ok(())
}

fn config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .protect_original_exact("stem")
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(20).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(
    source: &kasane_engine::Source,
    noise: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut batch = Batch::new()
        .upsert(Item::new("zz-baseline-target").field("stem", "baseline"))
        .upsert(
            Item::new("zz-usage-target")
                .field("stem", "usage")
                .rank_hint(100),
        )
        .upsert(
            Item::new("zz-directory-target")
                .field("stem", "directory")
                .rank_hint(50),
        )
        .upsert(
            Item::new("aa-guard-prefix")
                .field("stem", "guard-report")
                .rank_hint(i64::MAX),
        )
        .upsert(
            Item::new("zz-guard-exact")
                .field("stem", "guard")
                .rank_hint(i64::MIN),
        )
        .upsert(
            Item::new("aa-20mg-wrong")
                .field("stem", "20mg")
                .rank_hint(i64::MAX),
        )
        .upsert(
            Item::new("zz-2mg-exact")
                .field("stem", "2mg")
                .rank_hint(i64::MIN),
        );
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}"))
                .field_values("stem", ["baseline", "usage", "directory"]),
        );
    }
    source.apply_batch(batch)?;
    source.set_state(SourceState::Ready)?;
    Ok(())
}

fn validate_guards(
    engine: &Engine,
    source: &kasane_engine::Source,
    task: &Task,
    revision: kasane_engine::QueryRevision,
    snapshot: &Snapshot,
) -> Result<(), Box<dyn std::error::Error>> {
    if task.name == "tier_guard" {
        let first = snapshot
            .results()
            .first()
            .and_then(|result| result.item_id().key_utf8());
        if first != Some("zz-guard-exact") {
            return Err("maximum rank hint crossed the exact-match tier".into());
        }
    }
    if task.name == "numeric_guard" {
        let wrong = engine
            .diagnose_candidate(&ItemId::new(source.id().clone(), "aa-20mg-wrong"), revision)?;
        if wrong.evaluation != CandidateEvaluation::Unmatched {
            return Err("rank hint bypassed the protected numeric matcher".into());
        }
    }
    Ok(())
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
