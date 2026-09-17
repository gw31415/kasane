//! Fixed-corpus quality and first-correct comparison for short reading prefixes.
//! The corpus uses the sample CLI's actual provider. Timing covers query
//! submission through the engine snapshot, not terminal rendering.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateText, Confidence, Coverage, Engine, EngineConfig, FieldId, Item, ItemId,
    OriginSpan, RepresentationInput, RepresentationKind, RepresentationProvider,
    RepresentationState, RomanKanaExpander, SearchProfile, Snapshot, SourceState,
    TransformationReason, TypoConfig,
};
use serde_json::json;

const DEFAULT_NOISE_PER_PREFIX: usize = 1_200;
const DEFAULT_SAMPLES: usize = 20;
const SCHEMA: &str = "kasane.reading-priority.v3";

#[derive(Clone, Copy)]
struct ProviderCase {
    key: &'static str,
    stem: &'static str,
    expected_romaji: &'static str,
}

const PROVIDER_CASES: &[ProviderCase] = &[
    ProviderCase {
        key: "z-konkai",
        stem: "今回",
        expected_romaji: "konkai",
    },
    ProviderCase {
        key: "z-konbu",
        stem: "昆布",
        expected_romaji: "kobu",
    },
    ProviderCase {
        key: "z-konkyo",
        stem: "根拠",
        expected_romaji: "konkyo",
    },
    ProviderCase {
        key: "z-park",
        stem: "公園",
        expected_romaji: "kouen",
    },
    ProviderCase {
        key: "z-lecture",
        stem: "講演",
        expected_romaji: "kouen",
    },
    ProviderCase {
        key: "z-meal",
        stem: "ご飯",
        expected_romaji: "gohan",
    },
    ProviderCase {
        key: "z-afternoon",
        stem: "午後",
        expected_romaji: "gogo",
    },
    ProviderCase {
        key: "z-language",
        stem: "語学",
        expected_romaji: "gogaku",
    },
    ProviderCase {
        key: "z-mixed",
        stem: "東京CT",
        expected_romaji: "toukyouCT",
    },
    ProviderCase {
        key: "z-digestive",
        stem: "消化器内科",
        expected_romaji: "shoukakinaika",
    },
];

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target: Option<&'static str>,
    relevant: &'static [&'static str],
    require_target: bool,
    require_exact_rank_zero: bool,
}

const KO_READING_KEYS: &[&str] = &["z-konkai", "z-konbu", "z-konkyo", "z-park", "z-lecture"];
const KON_KANA_KEYS: &[&str] = &["z-konkai", "z-konkyo"];
const KOUEN_KEYS: &[&str] = &["z-park", "z-lecture"];
const GO_LITERAL_KEY: &[&str] = &["z-literal-go"];
const DIGESTIVE_KEY: &[&str] = &["z-digestive"];
const PUSHBIKE_LITERAL_KEY: &[&str] = &["z-literal-pushbike"];

const TASKS: &[Task] = &[
    Task {
        name: "two_letter_reading_prefix",
        query: "ko",
        target: Some("z-konkai"),
        relevant: KO_READING_KEYS,
        require_target: true,
        require_exact_rank_zero: false,
    },
    Task {
        name: "kana_reading_prefix",
        query: "こん",
        target: Some("z-konkai"),
        relevant: KON_KANA_KEYS,
        require_target: true,
        require_exact_rank_zero: false,
    },
    Task {
        name: "homophone_pair",
        query: "kouen",
        target: Some("z-park"),
        relevant: KOUEN_KEYS,
        require_target: true,
        require_exact_rank_zero: false,
    },
    Task {
        name: "short_english_literal",
        query: "go",
        target: Some("z-literal-go"),
        relevant: GO_LITERAL_KEY,
        require_target: true,
        require_exact_rank_zero: true,
    },
    Task {
        name: "one_letter_guard",
        query: "k",
        target: Some("z-konkai"),
        relevant: KO_READING_KEYS,
        require_target: false,
        require_exact_rank_zero: false,
    },
    Task {
        name: "short_no_answer",
        query: "qx",
        target: None,
        relevant: &[],
        require_target: false,
        require_exact_rank_zero: false,
    },
    Task {
        name: "mixed_control",
        query: "toukyouCT",
        target: Some("z-mixed"),
        relevant: &["z-mixed"],
        require_target: true,
        require_exact_rank_zero: false,
    },
    Task {
        name: "consonant_abbreviation",
        query: "shkakinaika",
        target: Some("z-digestive"),
        relevant: DIGESTIVE_KEY,
        require_target: true,
        require_exact_rank_zero: false,
    },
    Task {
        name: "long_english_literal_guard",
        query: "pushbike",
        target: Some("z-literal-pushbike"),
        relevant: PUSHBIKE_LITERAL_KEY,
        require_target: true,
        require_exact_rank_zero: true,
    },
];

#[derive(Default)]
struct Aggregate {
    first_target_us: Vec<u128>,
    complete_us: Vec<u128>,
    priority_count: usize,
    visible_count: usize,
    relevant_returned: usize,
    relevant_total: usize,
    false_returned: usize,
    result_slots: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_READING_PRIORITY_SAMPLES", DEFAULT_SAMPLES)?;
    let noise_per_prefix = env_usize(
        "KASANE_READING_PRIORITY_NOISE_PER_PREFIX",
        DEFAULT_NOISE_PER_PREFIX,
    )?;
    let modes = configured_modes()?;
    let provider = reading::JapaneseReadingProvider::new().map_err(io::Error::other)?;
    let candidate_count = noise_per_prefix * 2 + PROVIDER_CASES.len() + 3;
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "noise_per_prefix": noise_per_prefix,
            "candidate_count": candidate_count,
            "samples": samples,
            "modes": modes.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            "provider": provider.identity().version(),
            "snapshot": "all originals and provider readings registered before warm-up",
            "measurement": "set_query to coordinator-recorded first target Snapshot and complete Snapshot",
            "quality": "labelled final top-10; English tasks label only the exact literal as relevant",
        })
    )?;

    let mut expected_final = BTreeMap::<&'static str, Vec<String>>::new();
    for (mode, indexed) in modes {
        let engine = if indexed {
            Engine::new_indexed(config(), RomanKanaExpander::standard())?
        } else {
            Engine::new(config(), RomanKanaExpander::standard())?
        };
        let source = engine.create_source("reading-priority")?;
        source.set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )?;
        register_corpus(&source, &provider, noise_per_prefix)?;
        let ready = source.set_state(SourceState::Ready)?;
        wait_until(&engine, Duration::from_secs(15), |snapshot| {
            snapshot.store_revision() >= ready && snapshot.known_items() == candidate_count
        })?;
        warm(&engine)?;

        let mut aggregates = TASKS
            .iter()
            .map(|task| (task.name, Aggregate::default()))
            .collect::<BTreeMap<_, _>>();
        for sample in 0..samples {
            for task in TASKS {
                let target_id = task
                    .target
                    .map(|target| ItemId::new(source.id().clone(), target));
                engine.watch_candidate_timing(target_id.as_ref())?;
                let started = Instant::now();
                let revision = engine.set_query(task.query)?;
                let snapshot = wait_until_complete(&engine, revision, Duration::from_secs(15))?;
                let complete_us = started.elapsed().as_micros();
                if !snapshot.limitations().is_empty() {
                    return Err(format!("{} had incomplete search", task.name).into());
                }

                let result_keys = snapshot
                    .results()
                    .iter()
                    .map(|result| {
                        result
                            .item_id()
                            .key_utf8()
                            .expect("fixture keys are UTF-8")
                            .to_owned()
                    })
                    .collect::<Vec<_>>();
                match expected_final.get(task.name) {
                    Some(expected) if expected != &result_keys => {
                        return Err(format!(
                            "{} final results changed across samples or modes: {expected:?} != {result_keys:?}",
                            task.name
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        expected_final.insert(task.name, result_keys.clone());
                    }
                }

                let target_rank = task.target.and_then(|target| {
                    result_keys.iter().position(|candidate| candidate == target)
                });
                if task.require_target && target_rank.is_none() {
                    return Err(format!("{} target was not visible", task.name).into());
                }
                if task.require_exact_rank_zero && target_rank != Some(0) {
                    return Err(
                        format!("{} did not protect the literal exact match", task.name).into(),
                    );
                }
                if task.target.is_none() && !result_keys.is_empty() {
                    return Err(format!("{} produced false matches", task.name).into());
                }
                if task.name == "consonant_abbreviation" {
                    let result = target_rank
                        .and_then(|rank| snapshot.results().get(rank))
                        .ok_or("consonant abbreviation target disappeared")?;
                    if !result.evidence().iter().any(|evidence| {
                        evidence
                            .reasons()
                            .contains(&TransformationReason::ConsonantAbbreviation)
                    }) {
                        return Err("consonant abbreviation lost its distinct evidence".into());
                    }
                }
                if task.name == "long_english_literal_guard"
                    && let Some(decoy) = snapshot
                        .results()
                        .iter()
                        .find(|result| result.item_id().key_utf8() == Some("z-pushobike-reading"))
                {
                    let reasons = decoy
                        .evidence()
                        .iter()
                        .flat_map(|evidence| evidence.reasons())
                        .collect::<Vec<_>>();
                    if reasons.contains(&&TransformationReason::ConsonantAbbreviation)
                        || !reasons.contains(&&TransformationReason::Typo)
                    {
                        return Err(format!(
                            "long English hard negative has the wrong reasons: {reasons:?}"
                        )
                        .into());
                    }
                }

                let (priority, first_target_us) = if let Some(target_id) = target_id.as_ref() {
                    let diagnostic = engine.diagnose_candidate(target_id, revision)?;
                    (
                        diagnostic.priority_at_query_start,
                        diagnostic
                            .timing
                            .and_then(|timing| timing.first_snapshot)
                            .map(|duration| duration.as_micros()),
                    )
                } else {
                    (None, None)
                };
                let top = result_keys.iter().take(10).collect::<Vec<_>>();
                let top_keys = top.iter().map(|key| key.as_str()).collect::<Vec<_>>();
                let relevant_returned = top
                    .iter()
                    .filter(|key| task.relevant.contains(&key.as_str()))
                    .count();
                let false_returned = top.len() - relevant_returned;
                let aggregate = aggregates
                    .get_mut(task.name)
                    .expect("every task has an aggregate");
                if let Some(first_target_us) = first_target_us {
                    aggregate.first_target_us.push(first_target_us);
                }
                aggregate.complete_us.push(complete_us);
                aggregate.priority_count += usize::from(priority == Some(true));
                aggregate.visible_count += usize::from(target_rank.is_some());
                aggregate.relevant_returned += relevant_returned;
                aggregate.relevant_total += task.relevant.len();
                aggregate.false_returned += false_returned;
                aggregate.result_slots += top.len();

                writeln!(
                    io::stdout().lock(),
                    "{}",
                    json!({
                        "schema": SCHEMA,
                        "type": "task",
                        "sample": sample,
                        "mode": mode,
                        "task": task.name,
                        "query": task.query,
                        "target": task.target,
                        "priority_at_query_start": priority,
                        "first_target_snapshot_us": first_target_us,
                        "complete_query_us": complete_us,
                        "target_rank": target_rank,
                        "relevant_at_10": relevant_returned,
                        "labelled_relevant": task.relevant.len(),
                        "false_at_10": false_returned,
                        "top_10_keys": top_keys,
                        "matched_items": snapshot.matched_items(),
                        "evaluated_items": snapshot.evaluated_items(),
                        "candidate_index_version": snapshot.versions().candidate_index(),
                    })
                )?;
            }
        }

        for task in TASKS {
            let aggregate = aggregates
                .get_mut(task.name)
                .expect("every task has an aggregate");
            writeln!(
                io::stdout().lock(),
                "{}",
                json!({
                    "schema": SCHEMA,
                    "type": "summary",
                    "mode": mode,
                    "task": task.name,
                    "samples": samples,
                    "priority_count": aggregate.priority_count,
                    "target_visible_count": aggregate.visible_count,
                    "first_target_us_p50": percentile(&mut aggregate.first_target_us, 50),
                    "first_target_us_p95": percentile(&mut aggregate.first_target_us, 95),
                    "complete_us_p50": percentile(&mut aggregate.complete_us, 50),
                    "complete_us_p95": percentile(&mut aggregate.complete_us, 95),
                    "candidate_recall_basis_points": ratio_basis_points(aggregate.relevant_returned, aggregate.relevant_total),
                    "false_result_basis_points": ratio_basis_points(aggregate.false_returned, aggregate.result_slots),
                })
            )?;
        }
        engine.shutdown()?;
    }
    Ok(())
}

fn register_corpus(
    source: &kasane_engine::Source,
    provider: &reading::JapaneseReadingProvider,
    noise_per_prefix: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let stem_field = FieldId::new("stem");
    let mut batch = Batch::new();
    for number in 0..noise_per_prefix {
        batch = batch
            .upsert(
                Item::new(format!("k-{number:04}"))
                    .field("stem", "kxxxxxxxx")
                    .field("path", format!("noise/k-{number:04}.txt")),
            )
            .upsert(
                Item::new(format!("t-{number:04}"))
                    .field("stem", "txxxxxxxx")
                    .field("path", format!("noise/t-{number:04}.txt")),
            );
    }
    for candidate in PROVIDER_CASES {
        let representations =
            provider.representations(CandidateText::new(&stem_field, 0, candidate.stem))?;
        if !representations.iter().any(|representation| {
            matches!(
                representation.kind(),
                RepresentationKind::ReadingRomaji | RepresentationKind::ReadingMixedRomaji
            ) && representation.text() == candidate.expected_romaji
        }) {
            return Err(format!(
                "provider did not produce expected reading {:?} for {:?}: {:?}",
                candidate.expected_romaji,
                candidate.stem,
                representations
                    .iter()
                    .map(|representation| (representation.kind(), representation.text()))
                    .collect::<Vec<_>>()
            )
            .into());
        }
        let mut item = Item::new(candidate.key)
            .field("stem", candidate.stem)
            .field("path", format!("target/{}.txt", candidate.stem));
        for representation in representations {
            item = item.representation(representation);
        }
        batch = batch.upsert(item);
    }
    let hard_negative = "ぷしょびけ";
    batch = batch.upsert(
        Item::new("z-pushobike-reading")
            .field("stem", hard_negative)
            .field("path", "target/ぷしょびけ.txt")
            .representation(RepresentationInput::new(
                RepresentationKind::ReadingRomaji,
                "pushobike",
                vec![OriginSpan::new(
                    stem_field.clone(),
                    0,
                    0..hard_negative.len(),
                    0.."pushobike".len(),
                )],
                provider.identity().clone(),
                Confidence::CERTAIN,
                0,
            )),
    );
    batch = batch.upsert(
        Item::new("z-literal-go")
            .field("stem", "go")
            .field("path", "target/go.txt"),
    );
    batch = batch.upsert(
        Item::new("z-literal-pushbike")
            .field("stem", "pushbike")
            .field("path", "target/pushbike.txt"),
    );
    source.apply_batch(batch)?;
    Ok(())
}

fn warm(engine: &Engine) -> Result<(), Box<dyn std::error::Error>> {
    for task in TASKS {
        let revision = engine.set_query(task.query)?;
        let _ = wait_until_complete(engine, revision, Duration::from_secs(15))?;
    }
    engine.watch_candidate_timing(None)?;
    Ok(())
}

fn config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(50).expect("nonzero result limit"),
        ..EngineConfig::default()
    }
}

fn wait_until_complete(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    timeout: Duration,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(format!("reading priority timed out: {snapshot:?}").into());
        }
        thread::sleep(Duration::from_micros(50));
    }
}

fn wait_until(
    engine: &Engine,
    timeout: Duration,
    mut predicate: impl FnMut(&Snapshot) -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if predicate(&snapshot) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("reading priority timed out: {snapshot:?}").into());
        }
        thread::sleep(Duration::from_micros(50));
    }
}

fn env_usize(name: &str, default: usize) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(std::env::var(name)
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(default)
        .max(1))
}

fn configured_modes() -> Result<Vec<(&'static str, bool)>, Box<dyn std::error::Error>> {
    std::env::var("KASANE_READING_PRIORITY_MODES")
        .unwrap_or_else(|_| "full,indexed".to_owned())
        .split(',')
        .map(|mode| match mode.trim() {
            "full" => Ok(("full-scan", false)),
            "indexed" => Ok(("indexed", true)),
            other => Err(format!("unsupported reading-priority mode {other:?}").into()),
        })
        .collect()
}

fn percentile(samples: &mut [u128], percentile: usize) -> Option<u128> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some(samples[(samples.len() * percentile).div_ceil(100).saturating_sub(1)])
}

fn ratio_basis_points(numerator: usize, denominator: usize) -> Option<usize> {
    (denominator != 0).then(|| numerator.saturating_mul(10_000) / denominator)
}
