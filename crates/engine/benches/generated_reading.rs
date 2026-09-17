use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Confidence, Coverage, Engine, EngineConfig, FieldId, Item, LiteralOnly, OriginSpan,
    ProviderIdentity, RepresentationInput, RepresentationKind, SearchProfile, Snapshot,
    SourceState, TransformationReason,
};
use serde_json::json;

const SCHEMA: &str = "kasane.generated-reading.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Clone, Copy)]
enum Contract {
    UnknownRecall,
    VerifiedPrecedence,
    ExactPrecedence,
    NoAnswerRisk,
}

impl Contract {
    const fn name(self) -> &'static str {
        match self {
            Self::UnknownRecall => "unknown_recall",
            Self::VerifiedPrecedence => "verified_precedence",
            Self::ExactPrecedence => "exact_precedence",
            Self::NoAnswerRisk => "no_answer_risk",
        }
    }
}

#[derive(Clone, Copy)]
struct Task {
    query: &'static str,
    target: Option<&'static str>,
    contract: Contract,
}

const TASKS: &[Task] = &[
    Task {
        query: "yoshidashiryou",
        target: Some("generated-target"),
        contract: Contract::UnknownRecall,
    },
    Task {
        query: "knownreading",
        target: Some("verified"),
        contract: Contract::VerifiedPrecedence,
    },
    Task {
        query: "modelkey",
        target: Some("exact"),
        contract: Contract::ExactPrecedence,
    },
    Task {
        query: "fabricatedreading",
        target: None,
        contract: Contract::NoAnswerRisk,
    },
];

#[derive(Default)]
struct Aggregate {
    first_target_us: Vec<u128>,
    complete_us: Vec<u128>,
    target_visible: usize,
    target_rank_zero: usize,
    generated_results: usize,
    nonempty: usize,
}

struct Observation {
    first_target_us: Option<u128>,
    complete_us: u128,
    target_rank: Option<usize>,
    target_priority: Option<bool>,
    keys: Vec<String>,
    generated_keys: Vec<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_GENERATED_READING_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_GENERATED_READING_NOISE", DEFAULT_NOISE)?;
    let modes = configured_modes()?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 7,
            "modes": modes,
            "model_inference": "not measured; fixed model-labelled representations are registered before warm-up",
            "quality": "unknown-word recall versus generated false-result, verified-reading, and exact-original guards",
        })
    )?;

    for mode in modes {
        let generated = mode == "generated";
        let engine = Engine::new_indexed(config(), LiteralOnly)?;
        register_corpus(&engine, noise, generated)?;
        warm(&engine)?;
        let mut aggregates = TASKS
            .iter()
            .map(|task| (task.contract.name(), Aggregate::default()))
            .collect::<BTreeMap<_, _>>();
        let mut stable = BTreeMap::<&'static str, Vec<String>>::new();

        for sample in 0..samples {
            for task in TASKS {
                let observation = observe(&engine, task, Duration::from_secs(15))?;
                match stable.get(task.contract.name()) {
                    Some(expected) if expected != &observation.keys => {
                        return Err(format!(
                            "{mode}/{} changed complete results: {expected:?} != {:?}",
                            task.contract.name(),
                            observation.keys
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        stable.insert(task.contract.name(), observation.keys.clone());
                    }
                }
                validate(&mode, task, &observation)?;
                let aggregate = aggregates
                    .get_mut(task.contract.name())
                    .expect("task aggregate");
                if let Some(first_target_us) = observation.first_target_us {
                    aggregate.first_target_us.push(first_target_us);
                }
                aggregate.complete_us.push(observation.complete_us);
                aggregate.target_visible += usize::from(observation.target_rank.is_some());
                aggregate.target_rank_zero += usize::from(observation.target_rank == Some(0));
                aggregate.generated_results += observation.generated_keys.len();
                aggregate.nonempty += usize::from(!observation.keys.is_empty());

                if sample == 0 {
                    writeln!(
                        io::stdout().lock(),
                        "{}",
                        json!({
                            "schema": SCHEMA,
                            "type": "task",
                            "mode": mode,
                            "task": task.contract.name(),
                            "query": task.query,
                            "target_rank": observation.target_rank,
                            "target_priority": observation.target_priority,
                            "generated_keys": observation.generated_keys,
                            "top_10_keys": observation.keys,
                        })
                    )?;
                }
            }
        }

        for task in TASKS {
            let aggregate = aggregates
                .get_mut(task.contract.name())
                .expect("task aggregate");
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "task": task.contract.name(),
                    "samples": samples,
                    "target_visible_basis_points": basis_points(aggregate.target_visible, samples),
                    "target_rank_zero_basis_points": basis_points(aggregate.target_rank_zero, samples),
                    "nonempty_basis_points": basis_points(aggregate.nonempty, samples),
                    "generated_results_per_sample_basis_points": basis_points(aggregate.generated_results, samples),
                    "first_target_p50_us": percentile(&mut aggregate.first_target_us, 50),
                    "first_target_p95_us": percentile(&mut aggregate.first_target_us, 95),
                    "complete_p50_us": percentile(&mut aggregate.complete_us, 50),
                    "complete_p95_us": percentile(&mut aggregate.complete_us, 95),
                })
            )?;
        }
        engine.shutdown()?;
    }
    Ok(())
}

fn observe(
    engine: &Engine,
    task: &Task,
    timeout: Duration,
) -> Result<Observation, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let revision = engine.set_query(task.query)?;
    let deadline = started + timeout;
    let mut first_target_us = None;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_target_us.is_none()
                && let Some(target) = task.target
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id().key_utf8() == Some(target))
            {
                first_target_us = Some(started.elapsed().as_micros());
            }
            if snapshot.coverage() == Coverage::Complete {
                let results = snapshot.results().iter().take(10).collect::<Vec<_>>();
                let keys = results
                    .iter()
                    .map(|result| {
                        result
                            .item_id()
                            .key_utf8()
                            .expect("fixture key is UTF-8")
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                let target_rank = task
                    .target
                    .and_then(|target| keys.iter().position(|key| key == target));
                let target_priority = target_rank
                    .and_then(|rank| results.get(rank))
                    .map(|result| {
                        engine
                            .diagnose_candidate(result.item_id(), revision)
                            .map(|diagnostic| diagnostic.priority_at_query_start)
                    })
                    .transpose()?
                    .flatten();
                let generated_keys = results
                    .iter()
                    .filter(|result| {
                        result.evidence().iter().any(|evidence| {
                            matches!(
                                evidence.representation_kind(),
                                Some(
                                    RepresentationKind::GeneratedReadingKana
                                        | RepresentationKind::GeneratedReadingRomaji
                                )
                            ) && evidence
                                .reasons()
                                .contains(&TransformationReason::GeneratedReading)
                                && evidence.provider().is_some()
                                && evidence.representation_confidence().is_some()
                        })
                    })
                    .map(|result| {
                        result
                            .item_id()
                            .key_utf8()
                            .expect("fixture key is UTF-8")
                            .to_owned()
                    })
                    .collect();
                return Ok(Observation {
                    first_target_us,
                    complete_us: started.elapsed().as_micros(),
                    target_rank,
                    target_priority,
                    keys,
                    generated_keys,
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("{} timed out", task.contract.name()).into());
        }
        thread::yield_now();
    }
}

fn validate(
    mode: &str,
    task: &Task,
    observation: &Observation,
) -> Result<(), Box<dyn std::error::Error>> {
    let generated = mode == "generated";
    match task.contract {
        Contract::UnknownRecall => {
            if generated {
                if observation.target_rank != Some(0)
                    || observation.target_priority != Some(false)
                    || observation.generated_keys != ["generated-target"]
                {
                    return Err("generated mode lost the unindexed unknown-word contract".into());
                }
            } else if !observation.keys.is_empty() {
                return Err("baseline unexpectedly reached the unknown reading".into());
            }
        }
        Contract::VerifiedPrecedence => {
            if observation.target_rank != Some(0) {
                return Err("verified reading did not stay at rank zero".into());
            }
            let has_decoy = observation
                .generated_keys
                .iter()
                .any(|key| key == "generated-verified-decoy");
            if has_decoy != generated {
                return Err("generated verified-reading decoy contract changed".into());
            }
        }
        Contract::ExactPrecedence => {
            if observation.target_rank != Some(0) {
                return Err("exact original did not stay at rank zero".into());
            }
            let has_decoy = observation
                .generated_keys
                .iter()
                .any(|key| key == "generated-exact-decoy");
            if has_decoy != generated {
                return Err("generated exact-match decoy contract changed".into());
            }
        }
        Contract::NoAnswerRisk => {
            if generated {
                if observation.keys.first().map(String::as_str) != Some("wrong-generated")
                    || observation.generated_keys != ["wrong-generated"]
                {
                    return Err("generated mode did not expose the labelled no-answer risk".into());
                }
            } else if !observation.keys.is_empty() {
                return Err("baseline no-answer task produced a result".into());
            }
        }
    }
    Ok(())
}

fn register_corpus(
    engine: &Engine,
    noise: usize,
    generated: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("generated-reading")?;
    let verified_provider = ProviderIdentity::new("verified-reading", "fixture-1", 1)?;
    let generated_provider = ProviderIdentity::new("reading-model", "fixture-1", 1)?;
    let mut batch = Batch::new().upsert(
        Item::new("verified")
            .field("stem", "既知語")
            .representation(reading_input(
                &verified_provider,
                RepresentationKind::ReadingRomaji,
                "既知語",
                "knownreading",
                100,
                0,
            )),
    );
    for (key, original, reading, confidence, cost) in [
        ("generated-target", "𠮷田資料", "yoshidashiryou", 40, 20),
        (
            "generated-verified-decoy",
            "生成既知誤り",
            "knownreading",
            30,
            30,
        ),
        ("generated-exact-decoy", "生成完全候補", "modelkey", 40, 20),
        ("wrong-generated", "誤生成候補", "fabricatedreading", 40, 20),
    ] {
        let mut item = Item::new(key).field("stem", original);
        if generated {
            item = item.representation(reading_input(
                &generated_provider,
                RepresentationKind::GeneratedReadingRomaji,
                original,
                reading,
                confidence,
                cost,
            ));
        }
        batch = batch.upsert(item);
    }
    batch = batch
        .upsert(Item::new("exact").field("stem", "modelkey"))
        .upsert(Item::new("unrelated").field("stem", "unrelatedcontrol"));
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("zznoise{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + 7
    })?;
    Ok(())
}

fn reading_input(
    provider: &ProviderIdentity,
    kind: RepresentationKind,
    original: &str,
    reading: &str,
    confidence: u8,
    cost: u32,
) -> RepresentationInput {
    RepresentationInput::new(
        kind,
        reading,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..original.len(),
            0..reading.len(),
        )],
        provider.clone(),
        Confidence::from_percent(confidence).expect("fixture confidence"),
        cost,
    )
}

fn warm(engine: &Engine) -> Result<(), Box<dyn std::error::Error>> {
    for task in TASKS {
        let revision = engine.set_query(task.query)?;
        wait_until(engine, Duration::from_secs(15), |snapshot| {
            snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
        })?;
    }
    Ok(())
}

fn config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default().protect_original_exact("stem"),
        result_limit: NonZeroUsize::new(50).expect("non-zero"),
        worker_count: NonZeroUsize::new(1).expect("non-zero"),
        snapshot_batch: NonZeroUsize::new(64).expect("non-zero"),
        ..EngineConfig::default()
    }
}

fn configured_modes() -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let requested = std::env::var("KASANE_GENERATED_READING_MODES")
        .unwrap_or_else(|_| "baseline,generated".to_owned());
    let mut modes = Vec::new();
    for mode in requested.split(',').map(str::trim) {
        match mode {
            "baseline" | "generated" => modes.push(mode.to_owned()),
            "" => {}
            other => return Err(format!("unknown mode {other:?}").into()),
        }
    }
    if modes.is_empty() {
        return Err("at least one mode is required".into());
    }
    Ok(modes)
}

fn wait_until(
    engine: &Engine,
    timeout: Duration,
    mut condition: impl FnMut(&Snapshot) -> bool,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if condition(&snapshot) {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err("timed out".into());
        }
        thread::yield_now();
    }
}

fn env_usize(name: &str, default: usize) -> Result<usize, Box<dyn std::error::Error>> {
    match std::env::var(name) {
        Ok(value) => Ok(value.parse()?),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

fn percentile(values: &mut [u128], percentile: usize) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let index = (values.len() - 1) * percentile / 100;
    Some(values[index])
}

fn basis_points(numerator: usize, denominator: usize) -> usize {
    numerator
        .saturating_mul(10_000)
        .checked_div(denominator)
        .unwrap_or(0)
}
