use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    AndAggregation, Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, RankTier,
    SearchProfile, Snapshot, SourceState,
};
use serde_json::json;

const SCHEMA: &str = "kasane.and-ranking.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target: Option<&'static str>,
    prohibited: &'static [&'static str],
}

const TASKS: &[Task] = &[
    Task {
        name: "same_value_density",
        query: "alpha beta",
        target: Some("cohesive-dense"),
        prohibited: &[],
    },
    Task {
        name: "cross_value_exact",
        query: "gamma delta",
        target: Some("cross-exact"),
        prohibited: &[],
    },
    Task {
        name: "cross_field_only",
        query: "omega psi",
        target: Some("cross-only"),
        prohibited: &[],
    },
    Task {
        name: "quoted_phrase",
        query: "\"quoted phrase\"",
        target: Some("quoted-dense"),
        prohibited: &["quoted-split"],
    },
    Task {
        name: "duplicate_term",
        query: "repeat repeat",
        target: Some("repeat"),
        prohibited: &[],
    },
    Task {
        name: "no_answer",
        query: "never present",
        target: None,
        prohibited: &[],
    },
];

#[derive(Default)]
struct Aggregate {
    complete_us: Vec<u128>,
    target_visible: usize,
    target_rank_zero: usize,
    nonempty: usize,
}

struct Observation {
    keys: Vec<String>,
    target_rank: Option<usize>,
    target_tier: Option<u8>,
    target_cost: Option<u32>,
    complete_us: u128,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_AND_RANKING_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_AND_RANKING_NOISE", DEFAULT_NOISE)?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 10,
            "modes": ["legacy_sum", "worst_tier_cohesive_12"],
            "snapshot": "fixed corpus is fully registered before warm-up",
        })
    )?;

    for (mode, aggregation) in [
        ("legacy_sum", AndAggregation::Sum),
        (
            "worst_tier_cohesive_12",
            AndAggregation::WorstTier {
                value_switch_cost: 12,
            },
        ),
    ] {
        let profile = SearchProfile::default().and_aggregation(aggregation);
        let engine = Engine::new_indexed(config(profile), LiteralOnly)?;
        register_corpus(&engine, noise)?;
        warm(&engine)?;

        let mut aggregates = TASKS
            .iter()
            .map(|task| (task.name, Aggregate::default()))
            .collect::<BTreeMap<_, _>>();
        let mut stable = BTreeMap::<&'static str, Vec<String>>::new();

        for sample in 0..samples {
            for task in TASKS {
                let observation = observe(&engine, task)?;
                match stable.get(task.name) {
                    Some(expected) if expected != &observation.keys => {
                        return Err(format!(
                            "{mode}/{} changed complete results: {expected:?} != {:?}",
                            task.name, observation.keys
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        stable.insert(task.name, observation.keys.clone());
                    }
                }
                validate(mode, task, &observation)?;
                let aggregate = aggregates.get_mut(task.name).expect("aggregate");
                aggregate.complete_us.push(observation.complete_us);
                aggregate.target_visible += usize::from(observation.target_rank.is_some());
                aggregate.target_rank_zero += usize::from(observation.target_rank == Some(0));
                aggregate.nonempty += usize::from(!observation.keys.is_empty());

                if sample == 0 {
                    writeln!(
                        io::stdout().lock(),
                        "{}",
                        json!({
                            "schema": SCHEMA,
                            "type": "task",
                            "mode": mode,
                            "task": task.name,
                            "query": task.query,
                            "target_rank": observation.target_rank,
                            "target_tier": observation.target_tier,
                            "target_cost": observation.target_cost,
                            "top_10_keys": observation.keys,
                        })
                    )?;
                }
            }
        }

        for task in TASKS {
            let aggregate = aggregates.get_mut(task.name).expect("aggregate");
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "task": task.name,
                    "samples": samples,
                    "target_visible_basis_points": basis_points(aggregate.target_visible, samples),
                    "target_rank_zero_basis_points": basis_points(aggregate.target_rank_zero, samples),
                    "nonempty_basis_points": basis_points(aggregate.nonempty, samples),
                    "complete_p50_us": percentile(&mut aggregate.complete_us, 50),
                    "complete_p95_us": percentile(&mut aggregate.complete_us, 95),
                })
            )?;
        }
        engine.shutdown()?;
    }
    Ok(())
}

fn config(profile: SearchProfile) -> EngineConfig {
    EngineConfig {
        profile,
        result_limit: NonZeroUsize::new(50).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("and-ranking")?;
    let mut batch = Batch::new()
        .upsert(Item::new("cohesive-dense").field("stem", "alpha beta"))
        .upsert(
            Item::new("cohesive-split")
                .field("stem", "alpha x")
                .field("parent", "beta x"),
        )
        .upsert(
            Item::new("cross-exact")
                .field("stem", "gamma")
                .field("parent", "delta"),
        )
        .upsert(Item::new("cross-dense").field("stem", "gamma delta x"))
        .upsert(
            Item::new("cross-only")
                .field("stem", "omega")
                .field("parent", "psi"),
        )
        .upsert(Item::new("quoted-dense").field("stem", "quoted phrase"))
        .upsert(
            Item::new("quoted-split")
                .field("stem", "quoted")
                .field("parent", "phrase"),
        )
        .upsert(Item::new("repeat").field("stem", "repeat"))
        .upsert(Item::new("repeat-wide").field("stem", "repeat x repeat"))
        .upsert(Item::new("irrelevant").field("stem", "unrelated fixture"));
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}"))
                .field("stem", format!("zznoise{index:05} token{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + 10
    })?;
    Ok(())
}

fn warm(engine: &Engine) -> Result<(), Box<dyn std::error::Error>> {
    for task in TASKS {
        let revision = engine.set_query(task.query)?;
        wait_complete(engine, revision)?;
    }
    Ok(())
}

fn observe(engine: &Engine, task: &Task) -> Result<Observation, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let revision = engine.set_query(task.query)?;
    let snapshot = wait_complete(engine, revision)?;
    let complete_us = started.elapsed().as_micros();
    let keys = snapshot
        .results()
        .iter()
        .take(10)
        .map(|result| {
            result
                .item_id()
                .key_utf8()
                .expect("fixture keys are UTF-8")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let target_rank = task
        .target
        .and_then(|target| keys.iter().position(|key| key == target));
    let target = target_rank.and_then(|rank| snapshot.results().get(rank));
    Ok(Observation {
        keys,
        target_rank,
        target_tier: target.map(|result| result.score().tier().get()),
        target_cost: target.map(|result| result.score().cost()),
        complete_us,
    })
}

fn validate(
    mode: &str,
    task: &Task,
    observation: &Observation,
) -> Result<(), Box<dyn std::error::Error>> {
    if task.target.is_some() && observation.target_rank.is_none() {
        return Err(format!("{mode}/{} lost its target", task.name).into());
    }
    if task.target.is_none() && !observation.keys.is_empty() {
        return Err(format!("{mode}/{} produced a false result", task.name).into());
    }
    for prohibited in task.prohibited {
        if observation.keys.iter().any(|key| key == prohibited) {
            return Err(format!("{mode}/{} returned prohibited {prohibited}", task.name).into());
        }
    }
    match (mode, task.name, observation.target_rank) {
        ("legacy_sum", "same_value_density", Some(0)) => {
            return Err("legacy density fixture did not expose the split-value bias".into());
        }
        ("worst_tier_cohesive_12", "same_value_density", Some(0)) => {}
        ("worst_tier_cohesive_12", "same_value_density", _) => {
            return Err("cohesive aggregation did not promote the dense target".into());
        }
        (
            _,
            "cross_value_exact" | "cross_field_only" | "quoted_phrase" | "duplicate_term",
            Some(0),
        ) => {}
        (_, "cross_value_exact" | "cross_field_only" | "quoted_phrase" | "duplicate_term", _) => {
            return Err(format!("{mode}/{} lost rank zero", task.name).into());
        }
        _ => {}
    }
    if mode == "worst_tier_cohesive_12"
        && matches!(task.name, "cross_value_exact" | "cross_field_only")
        && (observation.target_tier != Some(RankTier::NORMALIZED_EXACT.get())
            || observation.target_cost != Some(12))
    {
        return Err(format!("{mode}/{} has the wrong tier or cohesion cost", task.name).into());
    }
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
