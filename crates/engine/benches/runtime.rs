use std::collections::BTreeSet;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, Item, ItemId, LiteralOnly, QueryCompiler, QueryRevision,
    Score, SearchDiagnostics, Snapshot, Source, SourceState, StoreRevision, Subscription,
};

const SCHEMA: &str = "kasane.runtime-benchmark.v3";
const INGEST_BATCH: usize = 4_000;
const UPDATE_BATCH: usize = 256;

#[derive(Debug)]
struct Config {
    sizes: Vec<usize>,
    samples: usize,
    top_k: Option<NonZeroUsize>,
    timeout: Duration,
    scenarios: BTreeSet<Scenario>,
    modes: BTreeSet<Mode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    FullScan,
    Indexed,
}

impl Mode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FullScan => "full_scan",
            Self::Indexed => "indexed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scenario {
    Search,
    Cancel,
    Batch,
}

impl Scenario {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Cancel => "cancel",
            Self::Batch => "batch_update_256",
        }
    }
}

#[derive(Debug)]
struct Fixture {
    engine: Engine,
    subscription: Subscription,
    source: Source,
    ingest_us: u128,
}

type TopK = Vec<(ItemId, Score)>;

#[derive(Debug, Clone)]
struct SearchMeasurement {
    standalone_compile_us: u128,
    submit_call_us: u128,
    initial_snapshot_us: u128,
    first_result_us: u128,
    complete_us: u128,
    final_results: usize,
    final_top_k: TopK,
    diagnostics: SearchDiagnostics,
}

#[derive(Debug, Clone)]
struct CancelMeasurement {
    old_complete_before_replacement: bool,
    replacement_submit_call_us: u128,
    replacement_initial_snapshot_us: u128,
    replacement_complete_us: u128,
    final_top_k: TopK,
}

#[derive(Debug, Clone)]
struct BatchMeasurement {
    apply_ack_us: u128,
    visible_complete_us: u128,
    final_results: usize,
    final_top_k: TopK,
}

#[derive(Debug, Default)]
struct ModeSamples {
    ingest: Vec<u128>,
    search: Vec<SearchMeasurement>,
    cancel: Vec<CancelMeasurement>,
    batch: Vec<BatchMeasurement>,
}

#[derive(Debug)]
struct ModeOutcome {
    mode: Mode,
    search: Option<TopK>,
    cancel: Option<TopK>,
    batch: Option<TopK>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env()?;
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());

    emit_config(&mut output, &config)?;

    for &item_count in &config.sizes {
        let top_k = config.top_k.unwrap_or_else(|| {
            NonZeroUsize::new(if item_count >= 100_000 { 100 } else { 50 })
                .expect("default benchmark Top-K is non-zero")
        });
        let mut samples_by_mode = config
            .modes
            .iter()
            .copied()
            .map(|mode| (mode, ModeSamples::default()))
            .collect::<std::collections::BTreeMap<_, _>>();

        for sample in 0..config.samples {
            // Alternating mode order limits a fixed cold/warm bias without
            // running both engines simultaneously and doubling peak RSS.
            let mut ordered_modes = config.modes.iter().copied().collect::<Vec<_>>();
            if sample % 2 == 1 {
                ordered_modes.reverse();
            }
            let mut outcomes = Vec::with_capacity(ordered_modes.len());

            for mode in ordered_modes {
                let fixture = Fixture::new(item_count, top_k, mode)?;
                let mode_samples = samples_by_mode.get_mut(&mode).expect("configured mode");
                mode_samples.ingest.push(fixture.ingest_us);
                emit_ingest_sample(
                    &mut output,
                    item_count,
                    top_k,
                    mode,
                    sample,
                    fixture.ingest_us,
                    process_rss_kib(),
                )?;
                let mut outcome = ModeOutcome {
                    mode,
                    search: None,
                    cancel: None,
                    batch: None,
                };

                if config.scenarios.contains(&Scenario::Search) {
                    let measurement = measure_search(
                        &fixture.engine,
                        &fixture.subscription,
                        "project",
                        config.timeout,
                    )?;
                    outcome.search = Some(measurement.final_top_k.clone());
                    emit_search_sample(
                        &mut output,
                        item_count,
                        top_k,
                        mode,
                        sample,
                        &measurement,
                        process_rss_kib(),
                    )?;
                    mode_samples.search.push(measurement);
                }

                if config.scenarios.contains(&Scenario::Cancel) {
                    let measurement = measure_cancel(
                        &fixture.engine,
                        &fixture.subscription,
                        sample,
                        config.timeout,
                    )?;
                    outcome.cancel = Some(measurement.final_top_k.clone());
                    emit_cancel_sample(
                        &mut output,
                        item_count,
                        top_k,
                        mode,
                        sample,
                        &measurement,
                        process_rss_kib(),
                    )?;
                    mode_samples.cancel.push(measurement);
                }

                if config.scenarios.contains(&Scenario::Batch) {
                    let measurement = measure_batch_update(
                        &fixture.engine,
                        &fixture.subscription,
                        &fixture.source,
                        config.timeout,
                    )?;
                    outcome.batch = Some(measurement.final_top_k.clone());
                    emit_batch_sample(
                        &mut output,
                        item_count,
                        top_k,
                        mode,
                        sample,
                        &measurement,
                        process_rss_kib(),
                    )?;
                    mode_samples.batch.push(measurement);
                }

                output.flush()?;
                let Fixture {
                    engine,
                    subscription,
                    source,
                    ..
                } = fixture;
                drop(subscription);
                drop(source);
                engine.shutdown()?;
                outcomes.push(outcome);
            }

            validate_top_k(&mut output, item_count, top_k, sample, &outcomes)?;
            output.flush()?;
        }

        for (mode, samples) in samples_by_mode {
            emit_summaries(&mut output, item_count, top_k, mode, &samples)?;
        }
        output.flush()?;
    }

    Ok(())
}

impl Config {
    fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let mut sizes = if let Some(value) = std::env::var_os("KASANE_BENCH_SIZES") {
            parse_sizes(&value.to_string_lossy())?
        } else if let Some(value) = std::env::var_os("KASANE_BENCH_ITEMS") {
            vec![parse_positive_usize(
                "KASANE_BENCH_ITEMS",
                &value.to_string_lossy(),
            )?]
        } else {
            vec![10_000, 100_000]
        };

        if env_flag("KASANE_BENCH_INCLUDE_1M")? && !sizes.contains(&1_000_000) {
            sizes.push(1_000_000);
        }
        sizes.sort_unstable();
        sizes.dedup();

        let samples = parse_optional_positive_usize("KASANE_BENCH_SAMPLES")?.unwrap_or(3);
        let top_k = parse_optional_positive_usize("KASANE_BENCH_TOP_K")?
            .map(|value| NonZeroUsize::new(value).expect("positive value is non-zero"));
        let timeout_secs =
            parse_optional_positive_usize("KASANE_BENCH_TIMEOUT_SECS")?.unwrap_or(30);
        let scenarios = parse_scenarios()?;
        let modes = parse_modes()?;

        Ok(Self {
            sizes,
            samples,
            top_k,
            timeout: Duration::from_secs(timeout_secs as u64),
            scenarios,
            modes,
        })
    }
}

impl Fixture {
    fn new(
        item_count: usize,
        top_k: NonZeroUsize,
        mode: Mode,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let engine_config = EngineConfig {
            result_limit: top_k,
            ..EngineConfig::default()
        };
        let engine = match mode {
            Mode::FullScan => Engine::new(engine_config, LiteralOnly)?,
            Mode::Indexed => Engine::new_indexed(engine_config, LiteralOnly)?,
        };
        let subscription = engine.subscribe()?;
        let source = engine.create_source("benchmark")?;

        let ingest_started = Instant::now();
        for start in (0..item_count).step_by(INGEST_BATCH) {
            let end = (start + INGEST_BATCH).min(item_count);
            let mut batch = Batch::new();
            for index in start..end {
                batch = batch.upsert(
                    Item::new(index.to_string())
                        .field("title", format!("project-{index:07}-検索-document.md"))
                        .field_values("keywords", ["rust", "editor", "search"]),
                );
            }
            source.apply_batch(batch)?;
        }
        source.set_state(SourceState::Ready)?;
        let ingest_us = ingest_started.elapsed().as_micros();

        Ok(Self {
            engine,
            subscription,
            source,
            ingest_us,
        })
    }
}

fn measure_search(
    engine: &Engine,
    subscription: &Subscription,
    query: &str,
    timeout: Duration,
) -> Result<SearchMeasurement, Box<dyn std::error::Error>> {
    // Same default compiler settings as the fixture Engine. This standalone
    // figure isolates compilation; submit/initial timings include publication.
    let standalone_started = Instant::now();
    let _program = QueryCompiler::literal_only().compile(query)?;
    let standalone_compile_us = standalone_started.elapsed().as_micros();

    let started = Instant::now();
    let pending = engine.submit_query(query)?;
    let submit_call_us = started.elapsed().as_micros();
    let revision = pending.wait()?;
    let initial_snapshot_us = started.elapsed().as_micros();

    let observed = wait_for_query(engine, subscription, revision, started, timeout, true)?;
    Ok(SearchMeasurement {
        standalone_compile_us,
        submit_call_us,
        initial_snapshot_us,
        first_result_us: observed.first_result_us.ok_or_else(|| {
            format!("query revision {revision} completed without a benchmark result")
        })?,
        complete_us: observed.complete_us,
        final_results: observed.final_results,
        final_top_k: observed.final_top_k,
        diagnostics: observed.diagnostics,
    })
}

fn measure_cancel(
    engine: &Engine,
    subscription: &Subscription,
    sample: usize,
    timeout: Duration,
) -> Result<CancelMeasurement, Box<dyn std::error::Error>> {
    let old_revision = engine.submit_query("project")?.wait()?;
    let old_complete_before_replacement = {
        let snapshot = engine.latest_snapshot()?;
        snapshot.query_revision() == old_revision && snapshot.coverage() == Coverage::Complete
    };

    let replacement = format!("benchmark-absent-{sample:04}");
    let started = Instant::now();
    let pending = engine.submit_query(replacement)?;
    let replacement_submit_call_us = started.elapsed().as_micros();
    let replacement_revision = pending.wait()?;
    let replacement_initial_snapshot_us = started.elapsed().as_micros();
    let observed = wait_for_query(
        engine,
        subscription,
        replacement_revision,
        started,
        timeout,
        false,
    )?;

    Ok(CancelMeasurement {
        old_complete_before_replacement,
        replacement_submit_call_us,
        replacement_initial_snapshot_us,
        replacement_complete_us: observed.complete_us,
        final_top_k: observed.final_top_k,
    })
}

fn measure_batch_update(
    engine: &Engine,
    subscription: &Subscription,
    source: &Source,
    timeout: Duration,
) -> Result<BatchMeasurement, Box<dyn std::error::Error>> {
    let query_revision = engine.submit_query("updated-benchmark-marker")?.wait()?;
    let baseline_started = Instant::now();
    wait_for_query(
        engine,
        subscription,
        query_revision,
        baseline_started,
        timeout,
        false,
    )?;

    let mut batch = Batch::new();
    for index in 0..UPDATE_BATCH {
        batch = batch.upsert(
            Item::new(index.to_string())
                .field(
                    "title",
                    format!("project-{index:07}-updated-benchmark-marker.md"),
                )
                .field_values("keywords", ["rust", "editor", "updated"]),
        );
    }

    let started = Instant::now();
    let acknowledgement = source.apply_batch(batch)?;
    let apply_ack_us = started.elapsed().as_micros();
    let snapshot = wait_for_store_revision(
        engine,
        subscription,
        query_revision,
        acknowledgement.store_revision,
        started,
        timeout,
    )?;
    if snapshot.results().is_empty() {
        return Err("256-item update was visible but yielded no benchmark result".into());
    }

    Ok(BatchMeasurement {
        apply_ack_us,
        visible_complete_us: started.elapsed().as_micros(),
        final_results: snapshot.results().len(),
        final_top_k: snapshot_top_k(&snapshot),
    })
}

#[derive(Debug, Clone)]
struct QueryObservation {
    first_result_us: Option<u128>,
    complete_us: u128,
    final_results: usize,
    final_top_k: TopK,
    diagnostics: SearchDiagnostics,
}

fn wait_for_query(
    engine: &Engine,
    subscription: &Subscription,
    revision: QueryRevision,
    started: Instant,
    timeout: Duration,
    require_result: bool,
) -> Result<QueryObservation, Box<dyn std::error::Error>> {
    let deadline = started + timeout;
    let mut first_result_us = None;

    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_result_us.is_none() && !snapshot.results().is_empty() {
                first_result_us = Some(started.elapsed().as_micros());
            }
            if snapshot.coverage() == Coverage::Complete {
                if require_result && first_result_us.is_none() {
                    return Err(format!(
                        "query revision {revision} reached Complete without results"
                    )
                    .into());
                }
                return Ok(QueryObservation {
                    first_result_us,
                    complete_us: started.elapsed().as_micros(),
                    final_results: snapshot.results().len(),
                    final_top_k: snapshot_top_k(&snapshot),
                    diagnostics: snapshot.diagnostics(),
                });
            }
        }
        wait_for_notification(subscription, deadline, revision)?;
    }
}

fn snapshot_top_k(snapshot: &Snapshot) -> TopK {
    snapshot
        .results()
        .iter()
        .map(|result| (result.item_id().clone(), result.score()))
        .collect()
}

fn wait_for_store_revision(
    engine: &Engine,
    subscription: &Subscription,
    query_revision: QueryRevision,
    store_revision: StoreRevision,
    started: Instant,
    timeout: Duration,
) -> Result<kasane_engine::Snapshot, Box<dyn std::error::Error>> {
    let deadline = started + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == query_revision
            && snapshot.store_revision() >= store_revision
            && snapshot.coverage() == Coverage::Complete
        {
            return Ok(snapshot);
        }
        wait_for_notification(subscription, deadline, query_revision)?;
    }
}

fn wait_for_notification(
    subscription: &Subscription,
    deadline: Instant,
    revision: QueryRevision,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    if now >= deadline {
        return Err(format!("benchmark query revision {revision} timed out").into());
    }
    let remaining = deadline.saturating_duration_since(now);
    let poll = remaining.min(Duration::from_millis(25));
    let _ = subscription.recv_timeout(poll)?;
    Ok(())
}

fn parse_sizes(value: &str) -> Result<Vec<usize>, Box<dyn std::error::Error>> {
    let sizes = value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| parse_positive_usize("KASANE_BENCH_SIZES", value))
        .collect::<Result<Vec<_>, _>>()?;
    if sizes.is_empty() {
        return Err("KASANE_BENCH_SIZES must contain at least one positive integer".into());
    }
    Ok(sizes)
}

fn parse_optional_positive_usize(name: &str) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    std::env::var_os(name)
        .map(|value| parse_positive_usize(name, &value.to_string_lossy()))
        .transpose()
}

fn parse_positive_usize(name: &str, value: &str) -> Result<usize, Box<dyn std::error::Error>> {
    let parsed = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {name}={value:?}: {error}"))?;
    if parsed == 0 {
        return Err(format!("{name} must be greater than zero").into());
    }
    Ok(parsed)
}

fn env_flag(name: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(false);
    };
    match value.to_string_lossy().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        value => Err(format!("invalid {name}={value:?}; use 1/0 or true/false").into()),
    }
}

fn parse_scenarios() -> Result<BTreeSet<Scenario>, Box<dyn std::error::Error>> {
    let Some(value) = std::env::var_os("KASANE_BENCH_SCENARIOS") else {
        return Ok([Scenario::Search, Scenario::Cancel, Scenario::Batch]
            .into_iter()
            .collect());
    };
    let mut scenarios = BTreeSet::new();
    for value in value.to_string_lossy().split(',').map(str::trim) {
        let scenario = match value {
            "search" => Scenario::Search,
            "cancel" => Scenario::Cancel,
            "batch" | "batch_update_256" => Scenario::Batch,
            "" => continue,
            other => {
                return Err(format!(
                    "unknown KASANE_BENCH_SCENARIOS entry {other:?}; use search,cancel,batch"
                )
                .into());
            }
        };
        scenarios.insert(scenario);
    }
    if scenarios.is_empty() {
        return Err("KASANE_BENCH_SCENARIOS must select at least one scenario".into());
    }
    Ok(scenarios)
}

fn parse_modes() -> Result<BTreeSet<Mode>, Box<dyn std::error::Error>> {
    let Some(value) = std::env::var_os("KASANE_BENCH_MODES") else {
        return Ok([Mode::FullScan, Mode::Indexed].into_iter().collect());
    };
    let mut modes = BTreeSet::new();
    for value in value.to_string_lossy().split(',').map(str::trim) {
        let mode = match value {
            "all" | "full" | "full_scan" => Mode::FullScan,
            "indexed" => Mode::Indexed,
            "" => continue,
            other => {
                return Err(
                    format!("unknown KASANE_BENCH_MODES entry {other:?}; use all,indexed").into(),
                );
            }
        };
        modes.insert(mode);
    }
    if modes.is_empty() {
        return Err("KASANE_BENCH_MODES must select at least one mode".into());
    }
    Ok(modes)
}

/// The process-wide RSS is an indicative sample, not mode-attributed memory.
/// `ps` reports KiB on macOS and Linux. Failure leaves the JSON value null.
fn process_rss_kib() -> Option<u64> {
    let output = Command::new("ps")
        .arg("-o")
        .arg("rss=")
        .arg("-p")
        .arg(std::process::id().to_string())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

fn optional_rss_json(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

fn validate_top_k(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    sample: usize,
    outcomes: &[ModeOutcome],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(full_scan) = outcomes
        .iter()
        .find(|outcome| outcome.mode == Mode::FullScan)
    else {
        return Ok(());
    };
    let Some(indexed) = outcomes
        .iter()
        .find(|outcome| outcome.mode == Mode::Indexed)
    else {
        return Ok(());
    };

    for (scenario, full, indexed) in [
        ("search", &full_scan.search, &indexed.search),
        ("cancel", &full_scan.cancel, &indexed.cancel),
        ("batch_update_256", &full_scan.batch, &indexed.batch),
    ] {
        let (Some(full), Some(indexed)) = (full, indexed) else {
            continue;
        };
        let equal = full == indexed;
        writeln!(
            output,
            "{{\"schema\":\"{SCHEMA}\",\"type\":\"validation\",\"scenario\":\"{scenario}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"modes\":[\"full_scan\",\"indexed\"],\"top_k_equal\":{equal},\"full_results\":{},\"indexed_results\":{}}}",
            full.len(),
            indexed.len(),
        )?;
        if !equal {
            output.flush()?;
            return Err(format!(
                "final Top-K differs for {scenario} with {items} items, sample {sample}"
            )
            .into());
        }
    }
    Ok(())
}

fn emit_config(output: &mut impl Write, config: &Config) -> io::Result<()> {
    let sizes = config
        .sizes
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let scenarios = config
        .scenarios
        .iter()
        .map(|scenario| format!("\"{}\"", scenario.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    let modes = config
        .modes
        .iter()
        .map(|mode| format!("\"{}\"", mode.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    let top_k = config
        .top_k
        .map_or_else(|| "null".to_owned(), |value| value.to_string());
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"config\",\"sizes\":[{sizes}],\"samples\":{},\"top_k\":{top_k},\"timeout_ms\":{},\"scenarios\":[{scenarios}],\"modes\":[{modes}],\"rss_scope\":\"whole_process\",\"rss_unit\":\"KiB\"}}",
        config.samples,
        config.timeout.as_millis(),
    )
}

fn emit_ingest_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    ingest_us: u128,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let mode = mode.as_str();
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"ingest\",\"mode\":\"{mode}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"ingest_us\":{ingest_us},\"process_rss_kib\":{rss_kib}}}"
    )
}

fn emit_search_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    measurement: &SearchMeasurement,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let mode = mode.as_str();
    let rss_kib = optional_rss_json(rss_kib);
    let diagnostics = measurement.diagnostics;
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"search\",\"mode\":\"{mode}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"standalone_compile_us\":{},\"submit_call_us\":{},\"initial_snapshot_us\":{},\"first_result_us\":{},\"complete_us\":{},\"final_results\":{},\"item_snapshot_us\":{},\"priority_selection_us\":{},\"priority_items\":{},\"worker_score_sum_us\":{},\"cache_scan_last_us\":{},\"top_k_selection_last_us\":{},\"top_k_trace_last_us\":{},\"publish_build_last_us\":{},\"publish_count\":{},\"cache_entries\":{},\"traced_results\":{},\"query_elapsed_us\":{},\"process_rss_kib\":{rss_kib}}}",
        measurement.standalone_compile_us,
        measurement.submit_call_us,
        measurement.initial_snapshot_us,
        measurement.first_result_us,
        measurement.complete_us,
        measurement.final_results,
        diagnostics.item_snapshot.as_micros(),
        diagnostics.priority_selection.as_micros(),
        diagnostics.priority_items,
        diagnostics.worker_score.as_micros(),
        diagnostics.cache_scan.as_micros(),
        diagnostics.top_k_selection.as_micros(),
        diagnostics.top_k_trace.as_micros(),
        diagnostics.publish_build.as_micros(),
        diagnostics.publish_count,
        diagnostics.cache_entries,
        diagnostics.traced_results,
        diagnostics.query_elapsed.as_micros(),
    )
}

fn emit_cancel_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    measurement: &CancelMeasurement,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let mode = mode.as_str();
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"cancel\",\"mode\":\"{mode}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"old_complete_before_replacement\":{},\"replacement_submit_call_us\":{},\"replacement_initial_snapshot_us\":{},\"replacement_complete_us\":{},\"process_rss_kib\":{rss_kib}}}",
        measurement.old_complete_before_replacement,
        measurement.replacement_submit_call_us,
        measurement.replacement_initial_snapshot_us,
        measurement.replacement_complete_us,
    )
}

fn emit_batch_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    measurement: &BatchMeasurement,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let mode = mode.as_str();
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"batch_update_256\",\"mode\":\"{mode}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"apply_ack_us\":{},\"visible_complete_us\":{},\"final_results\":{},\"process_rss_kib\":{rss_kib}}}",
        measurement.apply_ack_us, measurement.visible_complete_us, measurement.final_results,
    )
}

fn emit_summaries(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    samples: &ModeSamples,
) -> io::Result<()> {
    let ModeSamples {
        ingest,
        search,
        cancel,
        batch,
    } = samples;
    emit_summary(output, items, top_k, mode, "ingest", "ingest_us", ingest)?;

    for (metric, values) in [
        (
            "standalone_compile_us",
            search
                .iter()
                .map(|value| value.standalone_compile_us)
                .collect::<Vec<_>>(),
        ),
        (
            "submit_call_us",
            search
                .iter()
                .map(|value| value.submit_call_us)
                .collect::<Vec<_>>(),
        ),
        (
            "initial_snapshot_us",
            search
                .iter()
                .map(|value| value.initial_snapshot_us)
                .collect::<Vec<_>>(),
        ),
        (
            "first_result_us",
            search
                .iter()
                .map(|value| value.first_result_us)
                .collect::<Vec<_>>(),
        ),
        (
            "complete_us",
            search
                .iter()
                .map(|value| value.complete_us)
                .collect::<Vec<_>>(),
        ),
    ] {
        emit_summary(output, items, top_k, mode, "search", metric, &values)?;
    }

    for (metric, values) in [
        (
            "replacement_submit_call_us",
            cancel
                .iter()
                .map(|value| value.replacement_submit_call_us)
                .collect::<Vec<_>>(),
        ),
        (
            "replacement_initial_snapshot_us",
            cancel
                .iter()
                .map(|value| value.replacement_initial_snapshot_us)
                .collect::<Vec<_>>(),
        ),
        (
            "replacement_complete_us",
            cancel
                .iter()
                .map(|value| value.replacement_complete_us)
                .collect::<Vec<_>>(),
        ),
    ] {
        emit_summary(output, items, top_k, mode, "cancel", metric, &values)?;
    }

    for (metric, values) in [
        (
            "apply_ack_us",
            batch
                .iter()
                .map(|value| value.apply_ack_us)
                .collect::<Vec<_>>(),
        ),
        (
            "visible_complete_us",
            batch
                .iter()
                .map(|value| value.visible_complete_us)
                .collect::<Vec<_>>(),
        ),
    ] {
        emit_summary(
            output,
            items,
            top_k,
            mode,
            "batch_update_256",
            metric,
            &values,
        )?;
    }

    Ok(())
}

fn emit_summary(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    scenario: &str,
    metric: &str,
    values: &[u128],
) -> io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mode = mode.as_str();
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"summary\",\"scenario\":\"{scenario}\",\"mode\":\"{mode}\",\"metric\":\"{metric}\",\"unit\":\"us\",\"items\":{items},\"top_k\":{top_k},\"samples\":{},\"min\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        sorted.len(),
        sorted[0],
        percentile(&sorted, 50),
        percentile(&sorted, 95),
        percentile(&sorted, 99),
        sorted[sorted.len() - 1],
    )
}

fn percentile(sorted: &[u128], percentile: usize) -> u128 {
    let rank = percentile.saturating_mul(sorted.len()).saturating_add(99) / 100;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}
