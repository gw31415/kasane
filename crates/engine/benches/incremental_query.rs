use std::time::{Duration, Instant};

use kasane_engine::{
    Confidence, Coverage, Engine, EngineConfig, FieldId, Item, OriginSpan, ProviderIdentity,
    RepresentationInput, RepresentationKind, RomajiIncrementalDiagnostics, RomajiTable,
    RomanKanaExpander, SourceState,
};

const DEFAULT_SAMPLES: usize = 20;

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    prefixes: &'static [&'static str],
    target: &'static str,
    forbidden_final: Option<&'static str>,
}

const TASKS: &[Task] = &[
    Task {
        name: "pending_sh",
        prefixes: &["sh", "shi"],
        target: "city",
        forbidden_final: None,
    },
    Task {
        name: "pending_n",
        prefixes: &["kan", "kani"],
        target: "crab",
        forbidden_final: Some("intuition"),
    },
    Task {
        name: "unfinished_word",
        prefixes: &["kensak", "kensaku"],
        target: "search",
        forbidden_final: None,
    },
    Task {
        name: "carried_sokuon",
        prefixes: &["tamitt", "tamitti"],
        target: "tamitti",
        forbidden_final: None,
    },
    Task {
        name: "long_compound",
        prefixes: &[
            "sh",
            "sho",
            "shou",
            "shouk",
            "shouka",
            "shoukak",
            "shoukaki",
            "shoukakin",
            "shoukakina",
            "shoukakinai",
            "shoukakinaik",
            "shoukakinaika",
        ],
        target: "digestive",
        forbidden_final: None,
    },
];

#[derive(Default)]
struct Timings {
    submit_ns: Vec<u128>,
    first_correct_ns: Vec<u128>,
    complete_ns: Vec<u128>,
}

#[derive(Default)]
struct DiagnosticsTotal {
    cache_hits: u64,
    cache_misses: u64,
    reused_input_bytes: u64,
    newly_confirmed_input_bytes: u64,
    unstable_input_bytes: u64,
    cache_overflows: u64,
    max_cached_prefixes: usize,
    max_cached_output_paths: usize,
    max_cached_payload_bytes: usize,
}

impl DiagnosticsTotal {
    fn add(&mut self, value: RomajiIncrementalDiagnostics) {
        self.cache_hits = self.cache_hits.saturating_add(value.cache_hits);
        self.cache_misses = self.cache_misses.saturating_add(value.cache_misses);
        self.reused_input_bytes = self
            .reused_input_bytes
            .saturating_add(value.reused_input_bytes);
        self.newly_confirmed_input_bytes = self
            .newly_confirmed_input_bytes
            .saturating_add(value.newly_confirmed_input_bytes);
        self.unstable_input_bytes = self
            .unstable_input_bytes
            .saturating_add(value.unstable_input_bytes);
        self.cache_overflows = self.cache_overflows.saturating_add(value.cache_overflows);
        self.max_cached_prefixes = self.max_cached_prefixes.max(value.cached_prefixes);
        self.max_cached_output_paths = self.max_cached_output_paths.max(value.cached_output_paths);
        self.max_cached_payload_bytes = self
            .max_cached_payload_bytes
            .max(value.cached_payload_bytes);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = std::env::var("KASANE_INCREMENTAL_SAMPLES")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(DEFAULT_SAMPLES)
        .max(1);
    println!(
        "config samples={samples} tasks={} cache_entries=8 cache_outputs_per_prefix=64",
        TASKS.len()
    );

    let configured_modes =
        std::env::var("KASANE_INCREMENTAL_MODES").unwrap_or_else(|_| "disabled,reuse".to_owned());
    let modes = configured_modes
        .split(',')
        .map(|mode| match mode.trim() {
            "disabled" => Ok(("disabled", false)),
            "reuse" => Ok(("reuse", true)),
            other => Err(format!("unsupported incremental mode {other:?}")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (mode, reuse_enabled) in modes {
        let table = RomajiTable::standard().with_incremental_cache(reuse_enabled);
        let engine = fixture_engine(table.clone())?;
        warm_engine(&engine)?;
        table.clear_incremental_cache();
        for task in TASKS {
            let mut timings = task
                .prefixes
                .iter()
                .map(|_| Timings::default())
                .collect::<Vec<_>>();
            let mut diagnostics = DiagnosticsTotal::default();
            let mut final_forbidden_visible = false;

            for _ in 0..samples {
                table.clear_incremental_cache();
                for (index, query) in task.prefixes.iter().enumerate() {
                    let started = Instant::now();
                    let revision = engine.set_query(*query)?;
                    let submitted = started.elapsed();
                    let (first_correct, complete, forbidden_visible) = wait_for_query(
                        &engine,
                        revision,
                        task.target,
                        task.forbidden_final,
                        started,
                    )?;
                    timings[index].submit_ns.push(submitted.as_nanos());
                    timings[index]
                        .first_correct_ns
                        .push(first_correct.as_nanos());
                    timings[index].complete_ns.push(complete.as_nanos());
                    if index + 1 == task.prefixes.len() {
                        final_forbidden_visible |= forbidden_visible;
                    }
                }
                diagnostics.add(table.incremental_diagnostics());
            }

            for (query, timing) in task.prefixes.iter().zip(&mut timings) {
                println!(
                    "prefix mode={mode} task={} query={} submit_ns_p50={} submit_ns_p95={} first_correct_ns_p50={} first_correct_ns_p95={} complete_ns_p50={} complete_ns_p95={}",
                    task.name,
                    query,
                    percentile(&mut timing.submit_ns, 50),
                    percentile(&mut timing.submit_ns, 95),
                    percentile(&mut timing.first_correct_ns, 50),
                    percentile(&mut timing.first_correct_ns, 95),
                    percentile(&mut timing.complete_ns, 50),
                    percentile(&mut timing.complete_ns, 95),
                );
            }
            println!(
                "summary mode={mode} task={} samples={samples} final_forbidden_visible={} cache_hits={} cache_misses={} reused_input_bytes={} newly_confirmed_input_bytes={} unstable_input_bytes={} cache_overflows={} max_cached_prefixes={} max_cached_output_paths={} max_cached_payload_bytes={}",
                task.name,
                final_forbidden_visible,
                diagnostics.cache_hits,
                diagnostics.cache_misses,
                diagnostics.reused_input_bytes,
                diagnostics.newly_confirmed_input_bytes,
                diagnostics.unstable_input_bytes,
                diagnostics.cache_overflows,
                diagnostics.max_cached_prefixes,
                diagnostics.max_cached_output_paths,
                diagnostics.max_cached_payload_bytes,
            );
        }
        engine.shutdown()?;
    }
    Ok(())
}

fn warm_engine(engine: &Engine) -> Result<(), Box<dyn std::error::Error>> {
    for task in TASKS {
        for query in task.prefixes {
            let revision = engine.set_query(*query)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snapshot = engine.latest_snapshot()?;
                if snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!("warm-up query {query:?} timed out").into());
                }
                std::thread::yield_now();
            }
        }
    }
    Ok(())
}

fn fixture_engine(table: RomajiTable) -> Result<Engine, Box<dyn std::error::Error>> {
    let engine = Engine::new(
        EngineConfig::default(),
        RomanKanaExpander::with_table(table),
    )?;
    let source = engine.create_source("fixture")?;
    let provider = ProviderIdentity::new("incremental-fixture", "1", 1)?;
    for (key, original, reading) in [
        ("city", "市", "し"),
        ("intuition", "勘", "かん"),
        ("crab", "蟹", "かに"),
        ("search", "検索", "けんさく"),
        ("tamitti", "たみっち", "たみっち"),
        ("digestive", "消化器内科", "しょうかきないか"),
    ] {
        source.upsert(Item::new(key).field("stem", original).representation(
            RepresentationInput::new(
                RepresentationKind::ReadingKana,
                reading,
                vec![OriginSpan::new(
                    FieldId::new("stem"),
                    0,
                    0..original.len(),
                    0..reading.len(),
                )],
                provider.clone(),
                Confidence::CERTAIN,
                0,
            ),
        ))?;
    }
    source.set_state(SourceState::Ready)?;
    Ok(engine)
}

fn wait_for_query(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    target: &str,
    forbidden: Option<&str>,
    started: Instant,
) -> Result<(Duration, Duration, bool), Box<dyn std::error::Error>> {
    let deadline = started + Duration::from_secs(5);
    let mut first_correct = None;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_correct.is_none()
                && snapshot
                    .results()
                    .iter()
                    .any(|result| result.item_id().key_utf8() == Some(target))
            {
                first_correct = Some(started.elapsed());
            }
            if snapshot.coverage() == Coverage::Complete {
                let Some(first_correct) = first_correct else {
                    return Err(format!("target {target:?} was not visible at completion").into());
                };
                let forbidden_visible = forbidden.is_some_and(|forbidden| {
                    snapshot
                        .results()
                        .iter()
                        .any(|result| result.item_id().key_utf8() == Some(forbidden))
                });
                return Ok((first_correct, started.elapsed(), forbidden_visible));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("query revision {revision:?} timed out").into());
        }
        std::thread::yield_now();
    }
}

fn percentile(samples: &mut [u128], percentile: usize) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * percentile).div_ceil(100).saturating_sub(1)]
}
