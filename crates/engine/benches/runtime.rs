use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
#[cfg(feature = "bench-heap-profile")]
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Confidence, Coverage, Engine, EngineConfig, FieldId, InterpretationKind, Item, ItemId,
    LiteralOnly, MemoryDiagnostics, OriginSpan, ProviderIdentity, QueryCompiler, QueryRevision,
    ReplaceMode, RepresentationInput, RepresentationKind, RepresentationState, Score,
    SearchDiagnostics, Snapshot, Source, SourceState, StaticExpander, StoreRevision, Subscription,
};

const SCHEMA: &str = "kasane.runtime-benchmark.v3";
const INGEST_BATCH: usize = 4_000;
const UPDATE_BATCH: usize = 256;

#[cfg(feature = "bench-heap-profile")]
#[global_allocator]
static BENCH_HEAP_ALLOC: dhat::Alloc = dhat::Alloc;

#[derive(Debug)]
struct Config {
    sizes: Vec<usize>,
    samples: usize,
    top_k: Option<NonZeroUsize>,
    timeout: Duration,
    scenarios: BTreeSet<Scenario>,
    modes: BTreeSet<Mode>,
    memory_enabled: bool,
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
    Sparse,
    ReadingArrival,
    AtomicRebuild,
    EventReplay,
}

impl Scenario {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Cancel => "cancel",
            Self::Batch => "batch_update_256",
            Self::Sparse => "sparse_mixed",
            Self::ReadingArrival => "reading_arrival",
            Self::AtomicRebuild => "atomic_rebuild",
            Self::EventReplay => "event_replay",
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
    sparse: BTreeMap<&'static str, Vec<TaskMeasurement>>,
    reading_arrival: Vec<ArrivalMeasurement>,
    atomic_rebuild: BTreeMap<&'static str, Vec<ReplayCheckpoint>>,
    event_replay: BTreeMap<&'static str, Vec<ReplayCheckpoint>>,
}

#[derive(Debug)]
struct ModeOutcome {
    mode: Mode,
    search: Option<TopK>,
    cancel: Option<TopK>,
    batch: Option<TopK>,
    sparse: Option<Vec<(&'static str, TopK)>>,
    reading_arrival: Option<TopK>,
    atomic_rebuild: Option<Vec<(&'static str, TopK)>>,
    event_replay: Option<Vec<(&'static str, TopK)>>,
}

#[derive(Debug, Clone, Copy)]
struct SparseTask {
    name: &'static str,
    query: &'static str,
    expected_key: Option<&'static str>,
}

const SPARSE_TASKS: &[SparseTask] = &[
    SparseTask {
        name: "english_exact",
        query: "needlemark",
        expected_key: Some("literal-target"),
    },
    SparseTask {
        name: "ime_reading",
        query: "tamitti",
        expected_key: Some("kana-name"),
    },
    SparseTask {
        name: "compound_reading",
        query: "syokakinaika",
        expected_key: Some("digestive"),
    },
    SparseTask {
        name: "kanji_reading",
        query: "konkai",
        expected_key: Some("konkai"),
    },
    SparseTask {
        name: "no_match",
        query: "zz-no-candidate-42",
        expected_key: None,
    },
    SparseTask {
        name: "short_broad",
        query: "sh",
        expected_key: None,
    },
];

#[derive(Debug, Clone)]
struct TaskMeasurement {
    task: SparseTask,
    first_result_us: Option<u128>,
    first_correct_us: Option<u128>,
    complete_us: u128,
    final_results: usize,
    expected_rank: Option<usize>,
    final_top_k: TopK,
    diagnostics: SearchDiagnostics,
}

#[derive(Debug, Clone)]
struct ArrivalMeasurement {
    original_ack_us: u128,
    unmatched_complete_us: u128,
    reading_ack_us: u128,
    reading_visible_us: u128,
    final_top_k: TopK,
    diagnostics: SearchDiagnostics,
}

#[derive(Debug, Clone)]
struct ReplayCheckpoint {
    name: &'static str,
    ack_us: u128,
    visible_us: u128,
    query_revision: QueryRevision,
    store_revision: StoreRevision,
    candidate_index_generation: u64,
    dictionary_generation: u64,
    final_top_k: TopK,
    memory: Option<MemoryDiagnostics>,
    heap: Option<HeapSample>,
}

#[derive(Debug, Clone, Copy)]
struct HeapSample {
    current_bytes: usize,
    peak_bytes: usize,
    total_bytes: u64,
    total_blocks: u64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env()?;
    #[cfg(feature = "bench-heap-profile")]
    let _heap_profiler = {
        if !config.memory_enabled {
            return Err(
                "bench-heap-profile requires KASANE_BENCH_MEMORY=1; profiled time samples are not speed baselines"
                    .into(),
            );
        }
        let path = std::env::var_os("KASANE_BENCH_HEAP_PROFILE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target")
                    .join(format!("bench-heap-{}.json", std::process::id()))
            });
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        dhat::Profiler::builder()
            .file_name(path)
            .trim_backtraces(Some(8))
            .build()
    };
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
                #[cfg(feature = "bench-heap-profile")]
                emit_heap_sample(
                    &mut output,
                    item_count,
                    top_k,
                    mode,
                    sample,
                    "before_ingest",
                    process_heap_sample().expect("heap profiler runs during the benchmark"),
                    process_rss_kib(),
                )?;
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
                if config.memory_enabled {
                    let heap = process_heap_sample();
                    let memory = fixture.engine.memory_diagnostics()?;
                    emit_memory_sample(
                        &mut output,
                        item_count,
                        top_k,
                        mode,
                        sample,
                        "after_ingest",
                        memory,
                        heap,
                        process_rss_kib(),
                    )?;
                }
                let mut outcome = ModeOutcome {
                    mode,
                    search: None,
                    cancel: None,
                    batch: None,
                    sparse: None,
                    reading_arrival: None,
                    atomic_rebuild: None,
                    event_replay: None,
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
                    if config.memory_enabled {
                        let heap = process_heap_sample();
                        let memory = fixture.engine.memory_diagnostics()?;
                        emit_memory_sample(
                            &mut output,
                            item_count,
                            top_k,
                            mode,
                            sample,
                            "after_search",
                            memory,
                            heap,
                            process_rss_kib(),
                        )?;
                    }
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

                if config.scenarios.contains(&Scenario::Sparse) {
                    fixture.add_sparse_candidates()?;
                    let mut outcomes = Vec::with_capacity(SPARSE_TASKS.len());
                    for &task in SPARSE_TASKS {
                        let measurement = measure_sparse_task(
                            &fixture.engine,
                            &fixture.subscription,
                            task,
                            config.timeout,
                        )?;
                        emit_sparse_sample(
                            &mut output,
                            item_count,
                            top_k,
                            mode,
                            sample,
                            &measurement,
                            process_rss_kib(),
                        )?;
                        outcomes.push((task.name, measurement.final_top_k.clone()));
                        mode_samples
                            .sparse
                            .entry(task.name)
                            .or_default()
                            .push(measurement);
                    }
                    outcome.sparse = Some(outcomes);
                }
                if config.scenarios.contains(&Scenario::ReadingArrival) {
                    let measurement = measure_reading_arrival(
                        &fixture.engine,
                        &fixture.subscription,
                        &fixture.source,
                        config.timeout,
                    )?;
                    outcome.reading_arrival = Some(measurement.final_top_k.clone());
                    emit_reading_arrival_sample(
                        &mut output,
                        item_count,
                        top_k,
                        mode,
                        sample,
                        &measurement,
                        process_rss_kib(),
                    )?;
                    mode_samples.reading_arrival.push(measurement);
                }
                if config.scenarios.contains(&Scenario::AtomicRebuild) {
                    let checkpoints = measure_atomic_rebuild(
                        &fixture.engine,
                        &fixture.subscription,
                        &fixture.source,
                        item_count,
                        config.timeout,
                    )?;
                    outcome.atomic_rebuild = Some(
                        checkpoints
                            .iter()
                            .map(|checkpoint| (checkpoint.name, checkpoint.final_top_k.clone()))
                            .collect(),
                    );
                    for checkpoint in checkpoints {
                        emit_checkpoint_sample(
                            &mut output,
                            "atomic_rebuild",
                            item_count,
                            top_k,
                            mode,
                            sample,
                            &checkpoint,
                            process_rss_kib(),
                        )?;
                        emit_memory_sample(
                            &mut output,
                            item_count,
                            top_k,
                            mode,
                            sample,
                            checkpoint.name,
                            checkpoint.memory.expect("rebuild always captures memory"),
                            checkpoint.heap,
                            process_rss_kib(),
                        )?;
                        mode_samples
                            .atomic_rebuild
                            .entry(checkpoint.name)
                            .or_default()
                            .push(checkpoint);
                    }
                }
                if config.scenarios.contains(&Scenario::EventReplay) {
                    let checkpoints = measure_event_replay(
                        &fixture.engine,
                        &fixture.subscription,
                        &fixture.source,
                        config.timeout,
                        config.memory_enabled,
                    )?;
                    outcome.event_replay = Some(
                        checkpoints
                            .iter()
                            .map(|checkpoint| (checkpoint.name, checkpoint.final_top_k.clone()))
                            .collect(),
                    );
                    for checkpoint in checkpoints {
                        emit_checkpoint_sample(
                            &mut output,
                            "event_replay",
                            item_count,
                            top_k,
                            mode,
                            sample,
                            &checkpoint,
                            process_rss_kib(),
                        )?;
                        if let Some(memory) = checkpoint.memory {
                            emit_memory_sample(
                                &mut output,
                                item_count,
                                top_k,
                                mode,
                                sample,
                                checkpoint.name,
                                memory,
                                checkpoint.heap,
                                process_rss_kib(),
                            )?;
                        }
                        mode_samples
                            .event_replay
                            .entry(checkpoint.name)
                            .or_default()
                            .push(checkpoint);
                    }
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
                drop(engine);
                #[cfg(feature = "bench-heap-profile")]
                emit_heap_sample(
                    &mut output,
                    item_count,
                    top_k,
                    mode,
                    sample,
                    "after_shutdown",
                    process_heap_sample().expect("heap profiler runs during the benchmark"),
                    process_rss_kib(),
                )?;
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
        let memory_enabled = env_flag("KASANE_BENCH_MEMORY")?;
        if scenarios.contains(&Scenario::AtomicRebuild) && !memory_enabled {
            return Err("atomic_rebuild requires KASANE_BENCH_MEMORY=1".into());
        }

        Ok(Self {
            sizes,
            samples,
            top_k,
            timeout: Duration::from_secs(timeout_secs as u64),
            scenarios,
            modes,
            memory_enabled,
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

    fn add_sparse_candidates(&self) -> Result<(), Box<dyn std::error::Error>> {
        let provider = ProviderIdentity::new("benchmark-reading", "1", 1)?;
        let mut batch = Batch::new();
        for (key, path, reading) in [
            ("literal-target", "Downloads/needlemark.jpg", None),
            ("roman-exact", "Downloads/tamitti.jpg", None),
            ("kana-name", "Downloads/たみっち.jpg", Some("tamitti")),
            (
                "digestive",
                "Documents/消化器内科.txt",
                Some("syokakinaika"),
            ),
            ("konkai", "Documents/今回.txt", Some("konkai")),
            ("long-gap", "Library/t-a-m-i-t-t-i/memo.txt", None),
        ] {
            let name = path.rsplit('/').next().expect("benchmark filename");
            let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            let mut item = Item::new(key)
                .field("stem", stem)
                .field("name", name)
                .field("path", path);
            if let Some(reading) = reading {
                item = item.representation(RepresentationInput::new(
                    RepresentationKind::ReadingRomaji,
                    reading,
                    vec![OriginSpan::new(
                        FieldId::new("stem"),
                        0,
                        0..stem.len(),
                        0..reading.len(),
                    )],
                    provider.clone(),
                    Confidence::CERTAIN,
                    1,
                ));
            }
            batch = batch.upsert(item);
        }
        self.source.apply_batch(batch)?;
        Ok(())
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

    let observed = wait_for_query(engine, subscription, revision, started, timeout, true, None)?;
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

fn measure_sparse_task(
    engine: &Engine,
    subscription: &Subscription,
    task: SparseTask,
    timeout: Duration,
) -> Result<TaskMeasurement, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let revision = engine.submit_query(task.query)?.wait()?;
    let observed = wait_for_query(
        engine,
        subscription,
        revision,
        started,
        timeout,
        false,
        task.expected_key,
    )?;
    let expected_rank = task.expected_key.and_then(|key| {
        observed
            .final_top_k
            .iter()
            .position(|(id, _)| id.key_utf8() == Some(key))
    });
    if task.expected_key.is_some() && expected_rank.is_none() {
        return Err(format!("sparse benchmark task {} lost its known target", task.name).into());
    }
    if task.name == "ime_reading" {
        let decoy_rank = observed
            .final_top_k
            .iter()
            .position(|(id, _)| id.key_utf8() == Some("long-gap"));
        if !matches!(decoy_rank.zip(expected_rank), Some((decoy, correct)) if decoy > correct) {
            return Err("dense kana name did not outrank the long-path decoy".into());
        }
    }
    if task.name == "no_match" && observed.final_results != 0 {
        return Err("sparse no-match task unexpectedly returned candidates".into());
    }
    Ok(TaskMeasurement {
        task,
        first_result_us: observed.first_result_us,
        first_correct_us: observed.first_correct_us,
        complete_us: observed.complete_us,
        final_results: observed.final_results,
        expected_rank,
        final_top_k: observed.final_top_k,
        diagnostics: observed.diagnostics,
    })
}

fn measure_reading_arrival(
    engine: &Engine,
    subscription: &Subscription,
    source: &Source,
    timeout: Duration,
) -> Result<ArrivalMeasurement, Box<dyn std::error::Error>> {
    const KEY: &str = "late-reading";
    const STEM: &str = "未明";
    const READING: &str = "memei";
    let provider = ProviderIdentity::new("benchmark-late-reading", "1", 2)?;
    source.set_representation_provider(
        &provider,
        RepresentationState::Building {
            generation: 2,
            completed: 0,
            pending: 1,
        },
    )?;
    let original_started = Instant::now();
    let (_ack, item_revision) = source.upsert_with_item_revision(
        Item::new(KEY)
            .field("stem", STEM)
            .field("name", "未明.txt")
            .field("path", "Documents/未明.txt"),
    )?;
    let original_ack_us = original_started.elapsed().as_micros();

    let query_started = Instant::now();
    let query_revision = engine.submit_query(READING)?.wait()?;
    let before = wait_for_query(
        engine,
        subscription,
        query_revision,
        query_started,
        timeout,
        false,
        None,
    )?;
    if !before.final_top_k.is_empty() {
        return Err("unread candidate unexpectedly matched before reading arrival".into());
    }
    let baseline_revision = engine.latest_snapshot()?.store_revision();

    let reading_started = Instant::now();
    let id = ItemId::new(source.id().clone(), KEY);
    let accepted = source.upsert_representations_if_current(
        &id,
        item_revision,
        source.producer().epoch(),
        &provider,
        vec![RepresentationInput::new(
            RepresentationKind::ReadingRomaji,
            READING,
            vec![OriginSpan::new(
                FieldId::new("stem"),
                0,
                0..STEM.len(),
                0..READING.len(),
            )],
            provider.clone(),
            Confidence::CERTAIN,
            1,
        )],
    )?;
    if !accepted {
        return Err("current reading revision was rejected".into());
    }
    let reading_ack_us = reading_started.elapsed().as_micros();
    source.set_representation_state(RepresentationState::Ready { generation: 2 })?;

    let deadline = reading_started + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == query_revision
            && snapshot.store_revision() > baseline_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot
                .results()
                .iter()
                .any(|result| result.item_id() == &id)
        {
            return Ok(ArrivalMeasurement {
                original_ack_us,
                unmatched_complete_us: before.complete_us,
                reading_ack_us,
                reading_visible_us: reading_started.elapsed().as_micros(),
                final_top_k: snapshot_top_k(&snapshot),
                diagnostics: snapshot.diagnostics(),
            });
        }
        wait_for_notification(subscription, deadline, query_revision)?;
    }
}

fn measure_atomic_rebuild(
    engine: &Engine,
    subscription: &Subscription,
    source: &Source,
    item_count: usize,
    timeout: Duration,
) -> Result<Vec<ReplayCheckpoint>, Box<dyn std::error::Error>> {
    const OLD_QUERY: &str = "project";
    const NEW_QUERY: &str = "freshxx-target";

    let old_started = Instant::now();
    let old_revision = engine.submit_query(OLD_QUERY)?.wait()?;
    let old_observation = wait_for_query(
        engine,
        subscription,
        old_revision,
        old_started,
        timeout,
        true,
        None,
    )?;
    let old_top_k = old_observation.final_top_k;
    let before = static_rebuild_checkpoint(
        engine,
        old_revision,
        &old_top_k,
        "rebuild_before",
        old_started,
        old_started.elapsed().as_micros(),
    )?;
    if before.memory.expect("rebuild captures memory").corpus_items < item_count {
        return Err("rebuild baseline lost source candidates".into());
    }

    let replacement = source.begin_replace(ReplaceMode::Atomic)?;
    let stage_started = Instant::now();
    let mut stage_revision = before.store_revision;
    for start in (0..item_count).step_by(INGEST_BATCH) {
        let end = (start + INGEST_BATCH).min(item_count);
        let mut batch = Batch::new();
        for index in start..end {
            let title = if index == 0 {
                format!("{NEW_QUERY}-検索-document.md")
            } else {
                format!("freshxx-{index:07}-検索-document.md")
            };
            batch = batch.upsert(
                Item::new(index.to_string())
                    .field("title", title)
                    .field_values("keywords", ["rust", "editor", "search"]),
            );
        }
        stage_revision = replacement.apply_batch(batch)?.store_revision;
    }
    let stage_ack_us = stage_started.elapsed().as_micros();
    let _ = wait_for_store_revision(
        engine,
        subscription,
        old_revision,
        stage_revision,
        stage_started,
        timeout,
    )?;
    let staged = static_rebuild_checkpoint(
        engine,
        old_revision,
        &old_top_k,
        "rebuild_staged",
        stage_started,
        stage_ack_us,
    )?;
    let before_memory = before.memory.expect("rebuild captures memory");
    let staged_memory = staged.memory.expect("rebuild captures memory");
    if staged.store_revision <= before.store_revision
        || staged_memory.corpus_items != before_memory.corpus_items
        || staged_memory.staged_items != item_count
    {
        return Err("Atomic staging lost the old corpus or staged candidates".into());
    }

    let commit_started = Instant::now();
    let commit_ack = replacement.commit()?;
    let commit_ack_us = commit_started.elapsed().as_micros();
    let committed = replay_checkpoint(
        engine,
        subscription,
        old_revision,
        commit_ack.store_revision,
        commit_started,
        commit_ack_us,
        timeout,
        true,
        "rebuild_committed",
        &[],
    )?;
    let committed_memory = committed.memory.expect("rebuild captures memory");
    if committed_memory.corpus_items != item_count || committed_memory.staged_items != 0 {
        return Err("Atomic commit did not replace the old corpus exactly".into());
    }

    let target_started = Instant::now();
    let target_revision = engine.submit_query(NEW_QUERY)?.wait()?;
    let target = replay_checkpoint(
        engine,
        subscription,
        target_revision,
        commit_ack.store_revision,
        target_started,
        target_started.elapsed().as_micros(),
        timeout,
        true,
        "rebuild_target",
        &["0"],
    )?;
    Ok(vec![before, staged, committed, target])
}

fn static_rebuild_checkpoint(
    engine: &Engine,
    query_revision: QueryRevision,
    expected_top_k: &TopK,
    name: &'static str,
    started: Instant,
    ack_us: u128,
) -> Result<ReplayCheckpoint, Box<dyn std::error::Error>> {
    let snapshot = engine.latest_snapshot()?;
    if snapshot.query_revision() != query_revision
        || snapshot.coverage() != Coverage::Complete
        || !snapshot.limitations().is_empty()
        || &snapshot_top_k(&snapshot) != expected_top_k
    {
        return Err(format!("Atomic staging changed checkpoint {name}").into());
    }
    let visible_us = started.elapsed().as_micros();
    let heap = process_heap_sample();
    let memory = engine.memory_diagnostics()?;
    Ok(ReplayCheckpoint {
        name,
        ack_us,
        visible_us,
        query_revision,
        store_revision: snapshot.store_revision(),
        candidate_index_generation: snapshot.versions().candidate_index(),
        dictionary_generation: snapshot.versions().dictionary(),
        final_top_k: snapshot_top_k(&snapshot),
        memory: Some(memory),
        heap,
    })
}

fn measure_event_replay(
    engine: &Engine,
    subscription: &Subscription,
    source: &Source,
    timeout: Duration,
    memory_enabled: bool,
) -> Result<Vec<ReplayCheckpoint>, Box<dyn std::error::Error>> {
    const STEM: &str = "実行";
    const READING: &str = "jikkou";
    const HAN_KEY: &str = "replay-han";
    const EARLY_KEY: &str = "replay-early";
    const NEW_KEY: &str = "replay-new";

    let mut checkpoints = Vec::new();
    let initial_revision = engine.latest_snapshot()?.store_revision();
    let rapid_started = Instant::now();
    for partial in ["j", "ji", "jik"] {
        drop(engine.submit_query(partial)?);
    }
    let query_revision = engine.submit_query(READING)?.wait()?;
    let rapid_ack_us = rapid_started.elapsed().as_micros();
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        initial_revision,
        rapid_started,
        rapid_ack_us,
        timeout,
        memory_enabled,
        "rapid_final_query",
        &[],
    )?);

    let discovery_started = Instant::now();
    let discovery_ack = source.upsert(
        Item::new(EARLY_KEY)
            .field("stem", "jikkou-early")
            .field("name", "jikkou-early.txt")
            .field("path", "Documents/jikkou-early.txt"),
    )?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        discovery_ack.store_revision,
        discovery_started,
        discovery_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "original_arrival",
        &[EARLY_KEY],
    )?);

    let first_provider = ProviderIdentity::new("event-replay-reading", "1", 3)?;
    let original_started = Instant::now();
    source.set_representation_provider(
        &first_provider,
        RepresentationState::Building {
            generation: 3,
            completed: 0,
            pending: 1,
        },
    )?;
    let (original_ack, first_revision) = source.upsert_with_item_revision(
        Item::new(HAN_KEY)
            .field("stem", STEM)
            .field("name", "実行.txt")
            .field("path", "Documents/実行.txt"),
    )?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        original_ack.store_revision,
        original_started,
        original_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "reading_unavailable",
        &[EARLY_KEY],
    )?);
    let han_id = ItemId::new(source.id().clone(), HAN_KEY);
    let first_epoch = source.producer().epoch();

    let first_reading_started = Instant::now();
    if !source.upsert_representations_if_current(
        &han_id,
        first_revision,
        first_epoch,
        &first_provider,
        vec![replay_reading(&first_provider, STEM, READING)],
    )? {
        return Err("first replay reading was rejected".into());
    }
    let first_reading_ack_us = first_reading_started.elapsed().as_micros();
    let first_ready_revision =
        source.set_representation_state(RepresentationState::Ready { generation: 3 })?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        first_ready_revision,
        first_reading_started,
        first_reading_ack_us,
        timeout,
        memory_enabled,
        "first_reading_arrival",
        &[EARLY_KEY, HAN_KEY],
    )?);

    let next_provider = ProviderIdentity::new("event-replay-reading", "2", 4)?;
    let switch_started = Instant::now();
    source.set_representation_provider(
        &next_provider,
        RepresentationState::Building {
            generation: 4,
            completed: 0,
            pending: 1,
        },
    )?;
    let (switch_ack, next_revision) = source.upsert_with_item_revision(
        Item::new(HAN_KEY)
            .field("stem", STEM)
            .field("name", "実行.txt")
            .field("path", "Documents/実行.txt"),
    )?;
    if source.upsert_representations_if_current(
        &han_id,
        first_revision,
        first_epoch,
        &first_provider,
        vec![replay_reading(&first_provider, STEM, READING)],
    )? {
        return Err("old provider reading entered after provider switch".into());
    }
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        switch_ack.store_revision,
        switch_started,
        switch_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "provider_switched",
        &[EARLY_KEY],
    )?);

    let next_reading_started = Instant::now();
    if !source.upsert_representations_if_current(
        &han_id,
        next_revision,
        source.producer().epoch(),
        &next_provider,
        vec![replay_reading(&next_provider, STEM, READING)],
    )? {
        return Err("new provider reading was rejected".into());
    }
    let next_reading_ack_us = next_reading_started.elapsed().as_micros();
    let next_ready_revision =
        source.set_representation_state(RepresentationState::Ready { generation: 4 })?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        next_ready_revision,
        next_reading_started,
        next_reading_ack_us,
        timeout,
        memory_enabled,
        "new_reading_arrival",
        &[EARLY_KEY, HAN_KEY],
    )?);

    let delete_started = Instant::now();
    let delete_ack = source.remove(HAN_KEY)?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        delete_ack.store_revision,
        delete_started,
        delete_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "reading_deleted",
        &[EARLY_KEY],
    )?);

    let old_producer = source.producer();
    let replacement = source.begin_replace(ReplaceMode::Atomic)?;
    let stage_started = Instant::now();
    let stage_ack = replacement.upsert(
        Item::new(NEW_KEY)
            .field("stem", "jikkou-new")
            .field("name", "jikkou-new.txt")
            .field("path", "Documents/jikkou-new.txt"),
    )?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        stage_ack.store_revision,
        stage_started,
        stage_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "atomic_staged",
        &[EARLY_KEY],
    )?);
    let commit_started = Instant::now();
    let commit_ack = replacement.commit()?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        query_revision,
        commit_ack.store_revision,
        commit_started,
        commit_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "atomic_committed",
        &[NEW_KEY],
    )?);
    if old_producer
        .upsert(Item::new("replay-stale").field("stem", READING))
        .is_ok()
    {
        return Err("pre-replacement producer committed stale data".into());
    }
    if source.upsert_representations_if_current(
        &han_id,
        next_revision,
        first_epoch,
        &next_provider,
        vec![replay_reading(&next_provider, STEM, READING)],
    )? {
        return Err("deleted reading reappeared after atomic replacement".into());
    }

    let dictionary_started = Instant::now();
    let dictionary_revision = engine
        .replace_japanese_expander(StaticExpander::new().with(
            READING,
            STEM,
            InterpretationKind::DictionaryExact,
        ))?
        .ok_or("dictionary replacement did not recompile the active query")?;
    let dictionary_ack_us = dictionary_started.elapsed().as_micros();
    let dictionary_checkpoint = replay_checkpoint(
        engine,
        subscription,
        dictionary_revision,
        commit_ack.store_revision,
        dictionary_started,
        dictionary_ack_us,
        timeout,
        memory_enabled,
        "dictionary_recompiled",
        &[NEW_KEY],
    )?;
    if dictionary_checkpoint.dictionary_generation == 0
        || dictionary_checkpoint.query_revision == query_revision
    {
        return Err("dictionary replacement kept the old query or dictionary version".into());
    }
    checkpoints.push(dictionary_checkpoint);

    let cancelled_started = Instant::now();
    let cancelled_revision = engine.submit_query("zz-never-event-replay")?.wait()?;
    checkpoints.push(replay_checkpoint(
        engine,
        subscription,
        cancelled_revision,
        commit_ack.store_revision,
        cancelled_started,
        cancelled_started.elapsed().as_micros(),
        timeout,
        memory_enabled,
        "old_query_cancelled",
        &[],
    )?);
    if engine.latest_snapshot()?.query_revision() != cancelled_revision {
        return Err("old query snapshot resurfaced after cancellation".into());
    }
    Ok(checkpoints)
}

fn replay_reading(provider: &ProviderIdentity, stem: &str, reading: &str) -> RepresentationInput {
    RepresentationInput::new(
        RepresentationKind::ReadingRomaji,
        reading,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..stem.len(),
            0..reading.len(),
        )],
        provider.clone(),
        Confidence::CERTAIN,
        1,
    )
}

#[allow(clippy::too_many_arguments)]
fn replay_checkpoint(
    engine: &Engine,
    subscription: &Subscription,
    query_revision: QueryRevision,
    minimum_revision: StoreRevision,
    started: Instant,
    ack_us: u128,
    timeout: Duration,
    memory_enabled: bool,
    name: &'static str,
    expected_keys: &[&str],
) -> Result<ReplayCheckpoint, Box<dyn std::error::Error>> {
    let deadline = started + timeout;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == query_revision
            && snapshot.store_revision() >= minimum_revision
            && snapshot.coverage() == Coverage::Complete
        {
            let mut observed = snapshot
                .results()
                .iter()
                .map(|result| result.item_id().key_utf8().unwrap_or("<non-utf8>"))
                .collect::<Vec<_>>();
            observed.sort_unstable();
            let mut expected = expected_keys.to_vec();
            expected.sort_unstable();
            if observed == expected {
                if !snapshot.limitations().is_empty() {
                    return Err(format!("event replay checkpoint {name} had limitations").into());
                }
                let visible_us = started.elapsed().as_micros();
                let heap = if memory_enabled {
                    process_heap_sample()
                } else {
                    None
                };
                let memory = if memory_enabled {
                    Some(engine.memory_diagnostics()?)
                } else {
                    None
                };
                return Ok(ReplayCheckpoint {
                    name,
                    ack_us,
                    visible_us,
                    query_revision,
                    store_revision: snapshot.store_revision(),
                    candidate_index_generation: snapshot.versions().candidate_index(),
                    dictionary_generation: snapshot.versions().dictionary(),
                    final_top_k: snapshot_top_k(&snapshot),
                    memory,
                    heap,
                });
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("event replay checkpoint {name} timed out").into());
        }
        wait_for_notification(subscription, deadline, query_revision)?;
    }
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
        None,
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
        None,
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
    first_correct_us: Option<u128>,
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
    expected_key: Option<&str>,
) -> Result<QueryObservation, Box<dyn std::error::Error>> {
    let deadline = started + timeout;
    let mut first_result_us = None;
    let mut first_correct_us = None;

    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision {
            if first_result_us.is_none() && !snapshot.results().is_empty() {
                first_result_us = Some(started.elapsed().as_micros());
            }
            if first_correct_us.is_none()
                && expected_key.is_some_and(|key| {
                    snapshot
                        .results()
                        .iter()
                        .any(|result| result.item_id().key_utf8() == Some(key))
                })
            {
                first_correct_us = Some(started.elapsed().as_micros());
            }
            if snapshot.coverage() == Coverage::Complete {
                if !snapshot.limitations().is_empty() {
                    return Err(format!(
                        "benchmark query revision {revision} completed with limitations: {:?}",
                        snapshot.limitations()
                    )
                    .into());
                }
                if require_result && first_result_us.is_none() {
                    return Err(format!(
                        "query revision {revision} reached Complete without results"
                    )
                    .into());
                }
                return Ok(QueryObservation {
                    first_result_us,
                    first_correct_us,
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
        return Ok([
            Scenario::Search,
            Scenario::Cancel,
            Scenario::Batch,
            Scenario::Sparse,
            Scenario::ReadingArrival,
            Scenario::EventReplay,
        ]
        .into_iter()
        .collect());
    };
    let mut scenarios = BTreeSet::new();
    for value in value.to_string_lossy().split(',').map(str::trim) {
        let scenario = match value {
            "search" => Scenario::Search,
            "cancel" => Scenario::Cancel,
            "batch" | "batch_update_256" => Scenario::Batch,
            "sparse" | "sparse_mixed" => Scenario::Sparse,
            "arrival" | "reading_arrival" => Scenario::ReadingArrival,
            "rebuild" | "atomic_rebuild" => Scenario::AtomicRebuild,
            "replay" | "event_replay" => Scenario::EventReplay,
            "" => continue,
            other => {
                return Err(format!(
                    "unknown KASANE_BENCH_SCENARIOS entry {other:?}; use search,cancel,batch,sparse,arrival,rebuild,replay"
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

fn process_heap_sample() -> Option<HeapSample> {
    #[cfg(feature = "bench-heap-profile")]
    {
        let stats = dhat::HeapStats::get();
        Some(HeapSample {
            current_bytes: stats.curr_bytes,
            peak_bytes: stats.max_bytes,
            total_bytes: stats.total_bytes,
            total_blocks: stats.total_blocks,
        })
    }
    #[cfg(not(feature = "bench-heap-profile"))]
    {
        None
    }
}

#[cfg(feature = "bench-heap-profile")]
#[allow(clippy::too_many_arguments)]
fn emit_heap_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    checkpoint: &str,
    heap: HeapSample,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"heap\",\"checkpoint\":\"{checkpoint}\",\"mode\":\"{}\",\"base_items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"heap_current_requested_bytes\":{},\"heap_peak_requested_bytes\":{},\"heap_total_requested_bytes\":{},\"heap_total_blocks\":{},\"process_rss_kib\":{rss_kib}}}",
        mode.as_str(),
        heap.current_bytes,
        heap.peak_bytes,
        heap.total_bytes,
        heap.total_blocks,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_memory_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    checkpoint: &str,
    memory: MemoryDiagnostics,
    heap: Option<HeapSample>,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let rss_kib = optional_rss_json(rss_kib);
    let dictionary = memory
        .dictionary_payload_bytes
        .map_or_else(|| "null".to_owned(), |bytes| bytes.to_string());
    let (heap_current, heap_peak, heap_total, heap_blocks) = heap.map_or_else(
        || {
            (
                "null".to_owned(),
                "null".to_owned(),
                "null".to_owned(),
                "null".to_owned(),
            )
        },
        |sample| {
            (
                sample.current_bytes.to_string(),
                sample.peak_bytes.to_string(),
                sample.total_bytes.to_string(),
                sample.total_blocks.to_string(),
            )
        },
    );
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"memory\",\"checkpoint\":\"{checkpoint}\",\"mode\":\"{}\",\"base_items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"corpus_items\":{},\"staged_items\":{},\"prepared_text_views_total\":{},\"prepared_text_storages_distinct\":{},\"item_key_payload_bytes\":{},\"original_text_capacity_bytes\":{},\"derived_text_capacity_bytes\":{},\"prepared_char_capacity_bytes\":{},\"origin_span_capacity_bytes\":{},\"corpus_header_payload_bytes\":{},\"candidate_order_payload_bytes\":{},\"candidate_order_last_update_pair_payload_bytes\":{},\"index_tracking_payload_bytes\":{},\"index_key_capacity_bytes\":{},\"index_posting_payload_bytes\":{},\"cache_entry_payload_bytes\":{},\"queued_job_header_capacity_bytes\":{},\"worker_channel_slot_payload_bytes\":{},\"worker_scratch_capacity_bytes\":{},\"latest_snapshot_payload_bytes\":{},\"dictionary_payload_bytes\":{dictionary},\"counted_payload_bytes\":{},\"heap_current_requested_bytes\":{heap_current},\"heap_peak_requested_bytes\":{heap_peak},\"heap_total_requested_bytes\":{heap_total},\"heap_total_blocks\":{heap_blocks},\"process_rss_kib\":{rss_kib}}}",
        mode.as_str(),
        memory.corpus_items,
        memory.staged_items,
        memory.prepared_text_views_total,
        memory.prepared_text_storages_distinct,
        memory.item_key_payload_bytes,
        memory.original_text_capacity_bytes,
        memory.derived_text_capacity_bytes,
        memory.prepared_char_capacity_bytes,
        memory.origin_span_capacity_bytes,
        memory.corpus_header_payload_bytes,
        memory.candidate_order_payload_bytes,
        memory.candidate_order_last_update_pair_payload_bytes,
        memory.index_tracking_payload_bytes,
        memory.index_key_capacity_bytes,
        memory.index_posting_payload_bytes,
        memory.cache_entry_payload_bytes,
        memory.queued_job_header_capacity_bytes,
        memory.worker_channel_slot_payload_bytes,
        memory.worker_scratch_capacity_bytes,
        memory.latest_snapshot_payload_bytes,
        memory.counted_payload_bytes(),
    )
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
        (
            "reading_arrival",
            &full_scan.reading_arrival,
            &indexed.reading_arrival,
        ),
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
    if let (Some(full), Some(indexed)) = (&full_scan.sparse, &indexed.sparse) {
        if full.len() != indexed.len() {
            return Err("sparse task counts differ between modes".into());
        }
        for ((full_task, full_top_k), (indexed_task, indexed_top_k)) in full.iter().zip(indexed) {
            let equal = full_task == indexed_task && full_top_k == indexed_top_k;
            writeln!(
                output,
                "{{\"schema\":\"{SCHEMA}\",\"type\":\"validation\",\"scenario\":\"sparse_mixed\",\"task\":\"{full_task}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"modes\":[\"full_scan\",\"indexed\"],\"top_k_equal\":{equal},\"full_results\":{},\"indexed_results\":{}}}",
                full_top_k.len(),
                indexed_top_k.len(),
            )?;
            if !equal {
                output.flush()?;
                return Err(format!("final Top-K differs for sparse task {full_task}").into());
            }
        }
    }
    for (scenario, full, indexed) in [
        (
            "atomic_rebuild",
            &full_scan.atomic_rebuild,
            &indexed.atomic_rebuild,
        ),
        (
            "event_replay",
            &full_scan.event_replay,
            &indexed.event_replay,
        ),
    ] {
        let (Some(full), Some(indexed)) = (full, indexed) else {
            continue;
        };
        if full.len() != indexed.len() {
            return Err(format!("{scenario} checkpoint counts differ between modes").into());
        }
        for ((full_name, full_top_k), (indexed_name, indexed_top_k)) in full.iter().zip(indexed) {
            let equal = full_name == indexed_name && full_top_k == indexed_top_k;
            writeln!(
                output,
                "{{\"schema\":\"{SCHEMA}\",\"type\":\"validation\",\"scenario\":\"{scenario}\",\"checkpoint\":\"{full_name}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"modes\":[\"full_scan\",\"indexed\"],\"top_k_equal\":{equal},\"full_results\":{},\"indexed_results\":{}}}",
                full_top_k.len(),
                indexed_top_k.len(),
            )?;
            if !equal {
                output.flush()?;
                return Err(
                    format!("{scenario} checkpoint {full_name} differs between modes").into(),
                );
            }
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
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"config\",\"sizes\":[{sizes}],\"samples\":{},\"top_k\":{top_k},\"timeout_ms\":{},\"scenarios\":[{scenarios}],\"modes\":[{modes}],\"memory_enabled\":{},\"heap_profiler_enabled\":{},\"rss_scope\":\"whole_process\",\"rss_unit\":\"KiB\"}}",
        config.samples,
        config.timeout.as_millis(),
        config.memory_enabled,
        cfg!(feature = "bench-heap-profile"),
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
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"search\",\"mode\":\"{mode}\",\"items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"standalone_compile_us\":{},\"submit_call_us\":{},\"initial_snapshot_us\":{},\"first_result_us\":{},\"complete_us\":{},\"final_results\":{},\"item_snapshot_us\":{},\"priority_selection_us\":{},\"priority_items\":{},\"worker_score_sum_us\":{},\"cache_scan_last_us\":{},\"top_k_selection_last_us\":{},\"top_k_trace_last_us\":{},\"trace_cache_hits_last\":{},\"trace_cache_misses_last\":{},\"publish_build_last_us\":{},\"publish_count\":{},\"cache_entries\":{},\"traced_results\":{},\"query_elapsed_us\":{},\"process_rss_kib\":{rss_kib}}}",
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
        diagnostics.trace_cache_hits,
        diagnostics.trace_cache_misses,
        diagnostics.publish_build.as_micros(),
        diagnostics.publish_count,
        diagnostics.cache_entries,
        diagnostics.traced_results,
        diagnostics.query_elapsed.as_micros(),
    )
}

fn optional_u128_json(value: Option<u128>) -> String {
    value.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

fn emit_sparse_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    measurement: &TaskMeasurement,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let diagnostics = measurement.diagnostics;
    let first_result = optional_u128_json(measurement.first_result_us);
    let first_correct = optional_u128_json(measurement.first_correct_us);
    let expected_rank = measurement
        .expected_rank
        .map_or_else(|| "null".to_owned(), |rank| rank.to_string());
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"sparse_mixed\",\"task\":\"{}\",\"query\":\"{}\",\"mode\":\"{}\",\"base_items\":{items},\"added_items\":6,\"top_k\":{top_k},\"sample\":{sample},\"first_result_us\":{first_result},\"first_correct_us\":{first_correct},\"complete_us\":{},\"final_results\":{},\"expected_rank_zero_based\":{expected_rank},\"item_snapshot_us\":{},\"priority_selection_us\":{},\"priority_items\":{},\"worker_score_sum_us\":{},\"cache_scan_last_us\":{},\"top_k_selection_last_us\":{},\"top_k_trace_last_us\":{},\"publish_build_last_us\":{},\"publish_count\":{},\"process_rss_kib\":{rss_kib}}}",
        measurement.task.name,
        measurement.task.query,
        mode.as_str(),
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
    )
}

fn emit_reading_arrival_sample(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    measurement: &ArrivalMeasurement,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"reading_arrival\",\"mode\":\"{}\",\"base_items\":{items},\"added_items\":1,\"top_k\":{top_k},\"sample\":{sample},\"original_ack_us\":{},\"unmatched_complete_us\":{},\"reading_ack_us\":{},\"reading_visible_us\":{},\"final_results\":{},\"priority_items\":{},\"cache_scan_last_us\":{},\"top_k_trace_last_us\":{},\"process_rss_kib\":{rss_kib}}}",
        mode.as_str(),
        measurement.original_ack_us,
        measurement.unmatched_complete_us,
        measurement.reading_ack_us,
        measurement.reading_visible_us,
        measurement.final_top_k.len(),
        measurement.diagnostics.priority_items,
        measurement.diagnostics.cache_scan.as_micros(),
        measurement.diagnostics.top_k_trace.as_micros(),
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_checkpoint_sample(
    output: &mut impl Write,
    scenario: &str,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    sample: usize,
    checkpoint: &ReplayCheckpoint,
    rss_kib: Option<u64>,
) -> io::Result<()> {
    let rss_kib = optional_rss_json(rss_kib);
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"sample\",\"scenario\":\"{scenario}\",\"checkpoint\":\"{}\",\"mode\":\"{}\",\"base_items\":{items},\"top_k\":{top_k},\"sample\":{sample},\"ack_us\":{},\"visible_us\":{},\"query_revision\":{},\"store_revision\":{},\"candidate_index_generation\":{},\"dictionary_generation\":{},\"final_results\":{},\"process_rss_kib\":{rss_kib}}}",
        checkpoint.name,
        mode.as_str(),
        checkpoint.ack_us,
        checkpoint.visible_us,
        checkpoint.query_revision.get(),
        checkpoint.store_revision.get(),
        checkpoint.candidate_index_generation,
        checkpoint.dictionary_generation,
        checkpoint.final_top_k.len(),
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
        sparse,
        reading_arrival,
        atomic_rebuild,
        event_replay,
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

    for (&task, measurements) in sparse {
        for (metric, values) in [
            (
                "first_result_us",
                measurements
                    .iter()
                    .filter_map(|value| value.first_result_us)
                    .collect::<Vec<_>>(),
            ),
            (
                "first_correct_us",
                measurements
                    .iter()
                    .filter_map(|value| value.first_correct_us)
                    .collect::<Vec<_>>(),
            ),
            (
                "complete_us",
                measurements
                    .iter()
                    .map(|value| value.complete_us)
                    .collect::<Vec<_>>(),
            ),
            (
                "priority_selection_us",
                measurements
                    .iter()
                    .map(|value| value.diagnostics.priority_selection.as_micros())
                    .collect::<Vec<_>>(),
            ),
            (
                "worker_score_sum_us",
                measurements
                    .iter()
                    .map(|value| value.diagnostics.worker_score.as_micros())
                    .collect::<Vec<_>>(),
            ),
            (
                "cache_scan_last_us",
                measurements
                    .iter()
                    .map(|value| value.diagnostics.cache_scan.as_micros())
                    .collect::<Vec<_>>(),
            ),
            (
                "top_k_trace_last_us",
                measurements
                    .iter()
                    .map(|value| value.diagnostics.top_k_trace.as_micros())
                    .collect::<Vec<_>>(),
            ),
        ] {
            emit_sparse_summary(output, items, top_k, mode, task, metric, &values)?;
        }
    }
    for (metric, values) in [
        (
            "original_ack_us",
            reading_arrival
                .iter()
                .map(|value| value.original_ack_us)
                .collect::<Vec<_>>(),
        ),
        (
            "unmatched_complete_us",
            reading_arrival
                .iter()
                .map(|value| value.unmatched_complete_us)
                .collect::<Vec<_>>(),
        ),
        (
            "reading_ack_us",
            reading_arrival
                .iter()
                .map(|value| value.reading_ack_us)
                .collect::<Vec<_>>(),
        ),
        (
            "reading_visible_us",
            reading_arrival
                .iter()
                .map(|value| value.reading_visible_us)
                .collect::<Vec<_>>(),
        ),
    ] {
        emit_summary(
            output,
            items,
            top_k,
            mode,
            "reading_arrival",
            metric,
            &values,
        )?;
    }
    for (scenario, checkpoints) in [
        ("atomic_rebuild", atomic_rebuild),
        ("event_replay", event_replay),
    ] {
        for (&checkpoint, values) in checkpoints {
            for (metric, times) in [
                (
                    "ack_us",
                    values.iter().map(|value| value.ack_us).collect::<Vec<_>>(),
                ),
                (
                    "visible_us",
                    values
                        .iter()
                        .map(|value| value.visible_us)
                        .collect::<Vec<_>>(),
                ),
            ] {
                emit_checkpoint_summary(
                    output, scenario, items, top_k, mode, checkpoint, metric, &times,
                )?;
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_checkpoint_summary(
    output: &mut impl Write,
    scenario: &str,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    checkpoint: &str,
    metric: &str,
    values: &[u128],
) -> io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"summary\",\"scenario\":\"{scenario}\",\"checkpoint\":\"{checkpoint}\",\"mode\":\"{}\",\"metric\":\"{metric}\",\"unit\":\"us\",\"base_items\":{items},\"top_k\":{top_k},\"samples\":{},\"min\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        mode.as_str(),
        sorted.len(),
        sorted[0],
        percentile(&sorted, 50),
        percentile(&sorted, 95),
        percentile(&sorted, 99),
        sorted[sorted.len() - 1],
    )
}

fn emit_sparse_summary(
    output: &mut impl Write,
    items: usize,
    top_k: NonZeroUsize,
    mode: Mode,
    task: &str,
    metric: &str,
    values: &[u128],
) -> io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    writeln!(
        output,
        "{{\"schema\":\"{SCHEMA}\",\"type\":\"summary\",\"scenario\":\"sparse_mixed\",\"task\":\"{task}\",\"mode\":\"{}\",\"metric\":\"{metric}\",\"unit\":\"us\",\"base_items\":{items},\"added_items\":6,\"top_k\":{top_k},\"samples\":{},\"min\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        mode.as_str(),
        sorted.len(),
        sorted[0],
        percentile(&sorted, 50),
        percentile(&sorted, 95),
        percentile(&sorted, 99),
        sorted[sorted.len() - 1],
    )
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
