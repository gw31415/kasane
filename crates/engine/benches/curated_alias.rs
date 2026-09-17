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

const SCHEMA: &str = "kasane.curated-alias.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Alias,
    IdentityGuard,
    PolarityGuard,
    NumericGuard,
    Confidence,
    NoAnswer,
}

impl Group {
    const fn name(self) -> &'static str {
        match self {
            Self::Alias => "alias",
            Self::IdentityGuard => "identity_guard",
            Self::PolarityGuard => "polarity_guard",
            Self::NumericGuard => "numeric_guard",
            Self::Confidence => "confidence",
            Self::NoAnswer => "no_answer",
        }
    }
}

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target: Option<&'static str>,
    forbidden: &'static [&'static str],
    group: Group,
}

const TASKS: &[Task] = &[
    Task {
        name: "old_form",
        query: "医学資料",
        target: Some("old-form"),
        forbidden: &[],
        group: Group::Alias,
    },
    Task {
        name: "variant_form",
        query: "高橋資料",
        target: Some("variant-form"),
        forbidden: &[],
        group: Group::Alias,
    },
    Task {
        name: "okurigana",
        query: "取扱説明書",
        target: Some("okurigana"),
        forbidden: &[],
        group: Group::Alias,
    },
    Task {
        name: "specialist_abbreviation",
        query: "COPD",
        target: Some("specialist"),
        forbidden: &[],
        group: Group::Alias,
    },
    Task {
        name: "explicit_synonym",
        query: "コンピュータ",
        target: Some("synonym"),
        forbidden: &[],
        group: Group::Alias,
    },
    Task {
        name: "same_name_item_scope",
        query: "my-favorite",
        target: Some("same-name-target"),
        forbidden: &["same-name-other-id"],
        group: Group::IdentityGuard,
    },
    Task {
        name: "negative_polarity",
        query: "CHF-negative",
        target: Some("negative"),
        forbidden: &["positive"],
        group: Group::PolarityGuard,
    },
    Task {
        name: "positive_polarity",
        query: "CHF-positive",
        target: Some("positive"),
        forbidden: &["negative"],
        group: Group::PolarityGuard,
    },
    Task {
        name: "numeric_literal",
        query: "2mg",
        target: Some("dose-2"),
        forbidden: &["dose-20"],
        group: Group::NumericGuard,
    },
    Task {
        name: "confidence_order",
        query: "shared-alias",
        target: Some("confidence-high"),
        forbidden: &[],
        group: Group::Confidence,
    },
    Task {
        name: "absent_alias",
        query: "alias-that-does-not-exist",
        target: None,
        forbidden: &[],
        group: Group::NoAnswer,
    },
];

#[derive(Default)]
struct Aggregate {
    first_target_us: Vec<u128>,
    complete_us: Vec<u128>,
    target_visible: usize,
    target_rank_zero: usize,
    priority: usize,
    nonempty: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_CURATED_ALIAS_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_CURATED_ALIAS_NOISE", DEFAULT_NOISE)?;
    let modes = configured_modes()?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "samples": samples,
            "noise": noise,
            "candidate_count": noise + 13,
            "modes": modes,
            "snapshot": "all originals and curated aliases registered before warm-up",
            "quality": "labelled exact aliases plus item, polarity, numeric, confidence, and no-answer guards"
        })
    )?;

    let mut cross_mode_results = BTreeMap::<&'static str, Vec<String>>::new();
    for mode in modes {
        let engine = if mode == "indexed" {
            Engine::new_indexed(config(), LiteralOnly)?
        } else {
            Engine::new(config(), LiteralOnly)?
        };
        register_corpus(&engine, noise)?;
        warm(&engine)?;
        let mut aggregates = TASKS
            .iter()
            .map(|task| (task.name, Aggregate::default()))
            .collect::<BTreeMap<_, _>>();
        let mut stable_results = BTreeMap::<&'static str, Vec<String>>::new();

        for sample in 0..samples {
            for task in TASKS {
                let observation = observe(&engine, task, Duration::from_secs(15))?;
                match stable_results.get(task.name) {
                    Some(expected) if expected != &observation.keys => {
                        return Err(format!(
                            "{mode}/{} changed complete results: {expected:?} != {:?}",
                            task.name, observation.keys
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        stable_results.insert(task.name, observation.keys.clone());
                    }
                }
                match cross_mode_results.get(task.name) {
                    Some(expected) if expected != &observation.keys => {
                        return Err(format!(
                            "{mode}/{} differs across modes: {expected:?} != {:?}",
                            task.name, observation.keys
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        cross_mode_results.insert(task.name, observation.keys.clone());
                    }
                }
                validate(&mode, task, &observation)?;
                let aggregate = aggregates.get_mut(task.name).expect("task aggregate");
                if let Some(first_target_us) = observation.first_target_us {
                    aggregate.first_target_us.push(first_target_us);
                }
                aggregate.complete_us.push(observation.complete_us);
                aggregate.target_visible += usize::from(observation.target_rank.is_some());
                aggregate.target_rank_zero += usize::from(observation.target_rank == Some(0));
                aggregate.priority += usize::from(observation.priority == Some(true));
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
                            "group": task.group.name(),
                            "query": task.query,
                            "target_rank": observation.target_rank,
                            "priority": observation.priority,
                            "top_10_keys": observation.keys,
                        })
                    )?;
                }
            }
        }

        for task in TASKS {
            let aggregate = aggregates.get_mut(task.name).expect("task aggregate");
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "task": task.name,
                    "group": task.group.name(),
                    "samples": samples,
                    "target_visible_basis_points": basis_points(aggregate.target_visible, samples),
                    "target_rank_zero_basis_points": basis_points(aggregate.target_rank_zero, samples),
                    "priority_basis_points": basis_points(aggregate.priority, samples),
                    "nonempty_basis_points": basis_points(aggregate.nonempty, samples),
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

struct Observation {
    first_target_us: Option<u128>,
    complete_us: u128,
    target_rank: Option<usize>,
    priority: Option<bool>,
    keys: Vec<String>,
    target_alias_evidence: bool,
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
                let keys = snapshot
                    .results()
                    .iter()
                    .take(10)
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
                let target_result = target_rank.and_then(|rank| snapshot.results().get(rank));
                let priority = target_result
                    .map(|result| {
                        engine
                            .diagnose_candidate(result.item_id(), revision)
                            .map(|diagnostic| diagnostic.priority_at_query_start)
                    })
                    .transpose()?
                    .flatten();
                let target_alias_evidence = target_result.is_some_and(|result| {
                    result.evidence().iter().any(|evidence| {
                        evidence.representation_kind() == Some(RepresentationKind::Alias)
                            && evidence.reasons().contains(&TransformationReason::Alias)
                            && evidence.provider().is_some()
                            && evidence.representation_confidence().is_some()
                    })
                });
                return Ok(Observation {
                    first_target_us,
                    complete_us: started.elapsed().as_micros(),
                    target_rank,
                    priority,
                    keys,
                    target_alias_evidence,
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("{} timed out", task.name).into());
        }
        thread::yield_now();
    }
}

fn validate(
    mode: &str,
    task: &Task,
    observation: &Observation,
) -> Result<(), Box<dyn std::error::Error>> {
    if task.target.is_some() && observation.target_rank != Some(0) {
        return Err(format!("{mode}/{} lost target rank zero", task.name).into());
    }
    if task.target.is_none() && !observation.keys.is_empty() {
        return Err(format!("{mode}/{} produced a false result", task.name).into());
    }
    for forbidden in task.forbidden {
        if observation.keys.iter().any(|key| key == forbidden) {
            return Err(format!("{mode}/{} returned forbidden {forbidden}", task.name).into());
        }
    }
    if matches!(
        task.group,
        Group::Alias | Group::IdentityGuard | Group::PolarityGuard | Group::Confidence
    ) && !observation.target_alias_evidence
    {
        return Err(format!("{mode}/{} lost alias evidence", task.name).into());
    }
    if task.group == Group::Confidence
        && observation.keys.get(1).map(String::as_str) != Some("confidence-low")
    {
        return Err(format!("{mode}/{} lost confidence order", task.name).into());
    }
    Ok(())
}

fn register_corpus(engine: &Engine, noise: usize) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("curated-alias")?;
    let provider = ProviderIdentity::new("curated-aliases", "fixture-1", 1)?;
    let mut batch = Batch::new();
    for (key, original, alias, confidence, cost) in [
        ("old-form", "醫學資料", "医学資料", 100, 2),
        ("variant-form", "髙橋資料", "高橋資料", 98, 3),
        ("okurigana", "取扱い説明書", "取扱説明書", 96, 4),
        ("specialist", "慢性閉塞性肺疾患", "COPD", 95, 5),
        ("synonym", "電子計算機", "コンピュータ", 85, 8),
        ("same-name-target", "同名", "my-favorite", 100, 1),
        ("negative", "心不全なし", "CHF-negative", 100, 1),
        ("positive", "心不全あり", "CHF-positive", 100, 1),
        ("confidence-high", "高信頼", "shared-alias", 100, 2),
        ("confidence-low", "低信頼", "shared-alias", 40, 2),
    ] {
        batch = batch.upsert(
            Item::new(key)
                .field("stem", original)
                .representation(alias_input(&provider, original, alias, confidence, cost)),
        );
    }
    batch = batch
        .upsert(Item::new("same-name-other-id").field("stem", "同名"))
        .upsert(Item::new("dose-2").field("stem", "2mg"))
        .upsert(Item::new("dose-20").field("stem", "20mg"));
    for index in 0..noise {
        batch = batch.upsert(
            Item::new(format!("noise-{index:05}")).field("stem", format!("zznoise{index:05}")),
        );
    }
    source.apply_batch(batch)?;
    let revision = source.set_state(SourceState::Ready)?;
    wait_until(engine, Duration::from_secs(15), |snapshot| {
        snapshot.store_revision() >= revision && snapshot.known_items() == noise + 13
    })?;
    Ok(())
}

fn alias_input(
    provider: &ProviderIdentity,
    original: &str,
    alias: &str,
    confidence: u8,
    cost: u32,
) -> RepresentationInput {
    RepresentationInput::new(
        RepresentationKind::Alias,
        alias,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..original.len(),
            0..alias.len(),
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
    let requested =
        std::env::var("KASANE_CURATED_ALIAS_MODES").unwrap_or_else(|_| "full,indexed".to_owned());
    let mut modes = Vec::new();
    for mode in requested.split(',').map(str::trim) {
        match mode {
            "full" | "indexed" => modes.push(mode.to_owned()),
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
