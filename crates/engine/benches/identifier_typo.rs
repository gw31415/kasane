use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, SearchProfile, Snapshot, SourceState,
    TypoConfig,
};

const SCHEMA: &str = "kasane.identifier-typo.v1";
const DEFAULT_SAMPLES: usize = 20;
const DEFAULT_NOISE: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Exact,
    OneEdit,
    ShortGuard,
    ProtectedGuard,
    NoAnswer,
}

impl Group {
    const fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::OneEdit => "one_edit",
            Self::ShortGuard => "short_guard",
            Self::ProtectedGuard => "protected_guard",
            Self::NoAnswer => "no_answer",
        }
    }
}

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target: Option<&'static str>,
    group: Group,
}

const TASKS: &[Task] = &[
    Task {
        name: "exact_document",
        query: "document",
        target: Some("word-document"),
        group: Group::Exact,
    },
    Task {
        name: "exact_configuration",
        query: "configuration",
        target: Some("word-configuration"),
        group: Group::Exact,
    },
    Task {
        name: "exact_authentication",
        query: "authentication",
        target: Some("word-authentication"),
        group: Group::Exact,
    },
    Task {
        name: "duplicate_input",
        query: "documment",
        target: Some("word-document"),
        group: Group::OneEdit,
    },
    Task {
        name: "missing_input_character",
        query: "docment",
        target: Some("word-document"),
        group: Group::OneEdit,
    },
    Task {
        name: "substitution",
        query: "docunent",
        target: Some("word-document"),
        group: Group::OneEdit,
    },
    Task {
        name: "adjacent_transposition",
        query: "docuemnt",
        target: Some("word-document"),
        group: Group::OneEdit,
    },
    Task {
        name: "extra_input_character",
        query: "documentx",
        target: Some("word-document"),
        group: Group::OneEdit,
    },
    Task {
        name: "short_substitution",
        query: "readne",
        target: None,
        group: Group::ShortGuard,
    },
    Task {
        name: "short_candidate",
        query: "readmee",
        target: None,
        group: Group::ShortGuard,
    },
    Task {
        name: "version_symbol",
        query: "v1.3",
        target: None,
        group: Group::ProtectedGuard,
    },
    Task {
        name: "dose_digit",
        query: "2mg",
        target: None,
        group: Group::ProtectedGuard,
    },
    Task {
        name: "language_symbol",
        query: "C#",
        target: None,
        group: Group::ProtectedGuard,
    },
    Task {
        name: "two_edits_document",
        query: "documantx",
        target: None,
        group: Group::NoAnswer,
    },
    Task {
        name: "two_edits_configuration",
        query: "configuratonx",
        target: None,
        group: Group::NoAnswer,
    },
    Task {
        name: "unrelated_absent",
        query: "qxznever",
        target: None,
        group: Group::NoAnswer,
    },
];

const WORDS: &[&str] = &[
    "document",
    "download",
    "desktop",
    "readme",
    "license",
    "changelog",
    "configuration",
    "controller",
    "repository",
    "serializer",
    "migration",
    "middleware",
    "stylesheet",
    "javascript",
    "typescript",
    "workspace",
    "benchmark",
    "performance",
    "interface",
    "component",
    "application",
    "database",
    "network",
    "security",
    "authentication",
    "authorization",
];

#[derive(Default)]
struct Aggregate {
    complete_us: Vec<u128>,
    target_visible: usize,
    target_rank_zero: usize,
    nonempty: usize,
    result_slots: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = env_usize("KASANE_IDENTIFIER_TYPO_SAMPLES", DEFAULT_SAMPLES)?;
    let noise = env_usize("KASANE_IDENTIFIER_TYPO_NOISE", DEFAULT_NOISE)?;
    let modes = configured_modes()?;
    writeln!(
        io::stdout().lock(),
        "{}",
        json_object(&[
            ("schema", json_string(SCHEMA)),
            ("type", json_string("config")),
            ("samples", samples.to_string()),
            ("noise", noise.to_string()),
            ("candidate_count", (noise + WORDS.len() + 3).to_string()),
            (
                "modes",
                json_array(modes.iter().map(|(name, _)| json_string(name))),
            ),
        ])
    )?;

    for (mode, profile) in modes {
        let engine = Engine::new_indexed(config(profile), LiteralOnly)?;
        let source = engine.create_source("identifier-typo")?;
        let mut batch = Batch::new();
        for word in WORDS {
            batch = batch.upsert(Item::new(format!("word-{word}")).field("stem", *word));
        }
        batch = batch
            .upsert(Item::new("protected-version").field("stem", "v1.2"))
            .upsert(Item::new("protected-dose").field("stem", "20mg"))
            .upsert(Item::new("protected-language").field("stem", "C++"));
        for index in 0..noise {
            batch = batch.upsert(
                Item::new(format!("noise-{index:05}")).field("stem", synthetic_noise_word(index)),
            );
        }
        source.apply_batch(batch)?;
        let revision = source.set_state(SourceState::Ready)?;
        wait_until(&engine, Duration::from_secs(15), |snapshot| {
            snapshot.store_revision() >= revision
                && snapshot.known_items() == noise + WORDS.len() + 3
        })?;
        warm(&engine)?;

        let mut aggregates = TASKS
            .iter()
            .map(|task| (task.name, Aggregate::default()))
            .collect::<BTreeMap<_, _>>();
        let mut stable_results = BTreeMap::<&'static str, Vec<String>>::new();
        for sample in 0..samples {
            for task in TASKS {
                let started = Instant::now();
                let query_revision = engine.set_query(task.query)?;
                let snapshot = wait_complete(&engine, query_revision, Duration::from_secs(15))?;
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
                match stable_results.get(task.name) {
                    Some(expected) if expected != &keys => {
                        return Err(format!(
                            "{mode}/{} changed results across samples: {expected:?} != {keys:?}",
                            task.name
                        )
                        .into());
                    }
                    Some(_) => {}
                    None => {
                        stable_results.insert(task.name, keys.clone());
                    }
                }
                let rank = task
                    .target
                    .and_then(|target| keys.iter().position(|key| key == target));
                match task.group {
                    Group::Exact if rank != Some(0) => {
                        return Err(format!("{mode}/{} lost exact rank zero", task.name).into());
                    }
                    Group::OneEdit if mode != "disabled" && rank.is_none() => {
                        return Err(format!("{mode}/{} lost its one-edit target", task.name).into());
                    }
                    Group::ShortGuard | Group::ProtectedGuard if !keys.is_empty() => {
                        return Err(format!("{mode}/{} violated its guard", task.name).into());
                    }
                    Group::NoAnswer if mode != "permissive" && !keys.is_empty() => {
                        return Err(format!("{mode}/{} produced a false result", task.name).into());
                    }
                    _ => {}
                }
                let aggregate = aggregates.get_mut(task.name).expect("task aggregate");
                aggregate.complete_us.push(complete_us);
                aggregate.target_visible += usize::from(rank.is_some());
                aggregate.target_rank_zero += usize::from(rank == Some(0));
                aggregate.nonempty += usize::from(!keys.is_empty());
                aggregate.result_slots += keys.len();

                if sample == 0 {
                    writeln!(
                        io::stdout().lock(),
                        "{}",
                        json_object(&[
                            ("schema", json_string(SCHEMA)),
                            ("type", json_string("task")),
                            ("mode", json_string(mode)),
                            ("task", json_string(task.name)),
                            ("group", json_string(task.group.name())),
                            ("query", json_string(task.query)),
                            (
                                "target_rank",
                                rank.map_or_else(|| "null".to_owned(), |rank| rank.to_string()),
                            ),
                            ("top_10_keys", json_array(keys.iter().map(json_string))),
                        ])
                    )?;
                }
            }
        }

        for task in TASKS {
            let aggregate = aggregates.get_mut(task.name).expect("task aggregate");
            writeln!(
                io::stdout().lock(),
                "{}",
                json_object(&[
                    ("schema", json_string(SCHEMA)),
                    ("type", json_string("summary")),
                    ("mode", json_string(mode)),
                    ("task", json_string(task.name)),
                    ("group", json_string(task.group.name())),
                    ("samples", samples.to_string()),
                    (
                        "target_visible_basis_points",
                        basis_points(aggregate.target_visible, samples).to_string(),
                    ),
                    (
                        "target_rank_zero_basis_points",
                        basis_points(aggregate.target_rank_zero, samples).to_string(),
                    ),
                    (
                        "nonempty_basis_points",
                        basis_points(aggregate.nonempty, samples).to_string(),
                    ),
                    (
                        "mean_top_10_size_basis_points",
                        basis_points(aggregate.result_slots, samples * 10).to_string(),
                    ),
                    (
                        "complete_p50_us",
                        percentile(&mut aggregate.complete_us, 50).to_string(),
                    ),
                    (
                        "complete_p95_us",
                        percentile(&mut aggregate.complete_us, 95).to_string(),
                    ),
                ])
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

fn conservative_config() -> TypoConfig {
    TypoConfig::for_ascii_identifier()
}

fn configured_modes() -> Result<Vec<(&'static str, SearchProfile)>, Box<dyn std::error::Error>> {
    let requested = std::env::var("KASANE_IDENTIFIER_TYPO_MODES")
        .unwrap_or_else(|_| "disabled,conservative,permissive".to_owned());
    let mut modes = Vec::new();
    for mode in requested.split(',').map(str::trim) {
        let profile = SearchProfile::default().protect_original_exact("stem");
        let entry = match mode {
            "disabled" => ("disabled", profile),
            "conservative" => (
                "conservative",
                profile.identifier_typo_field("stem", conservative_config()),
            ),
            "permissive" => (
                "permissive",
                profile.identifier_typo_field("stem", TypoConfig::default()),
            ),
            "" => continue,
            other => return Err(format!("unknown mode {other:?}").into()),
        };
        modes.push(entry);
    }
    if modes.is_empty() {
        return Err("at least one identifier typo mode is required".into());
    }
    Ok(modes)
}

fn synthetic_noise_word(mut index: usize) -> String {
    let mut output = String::from("zznoise");
    for _ in 0..6 {
        output.push((b'a' + (index % 26) as u8) as char);
        index /= 26;
    }
    output
}

fn warm(engine: &Engine) -> Result<(), Box<dyn std::error::Error>> {
    for task in TASKS {
        let revision = engine.set_query(task.query)?;
        wait_complete(engine, revision, Duration::from_secs(15))?;
    }
    Ok(())
}

fn wait_complete(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    timeout: Duration,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    wait_until(engine, timeout, |snapshot| {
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

fn json_string(value: impl AsRef<str>) -> String {
    let mut output = String::from("\"");
    for ch in value.as_ref().chars() {
        match ch {
            '\"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch.is_control() => output.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => output.push(ch),
        }
    }
    output.push('\"');
    output
}

fn json_array(values: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", values.into_iter().collect::<Vec<_>>().join(","))
}

fn json_object(fields: &[(&str, String)]) -> String {
    let fields = fields
        .iter()
        .map(|(key, value)| format!("{}:{value}", json_string(key)))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{fields}}}")
}
