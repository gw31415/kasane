//! P04 prototype: compare one, two, and three isolated Lindera workers while
//! the same engine serves searches. One source per worker keeps their existing
//! EnrichmentQueue state semantics intact in this benchmark only.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::collections::HashMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, Engine, EngineConfig, EnrichmentOutcome, EnrichmentQueue, Item, ItemId,
    ItemRevision, ProducerEpoch, RomanKanaExpander, SearchProfile, SourceState, TypoConfig,
};
use serde_json::json;

const SCHEMA: &str = "kasane.reading-pool.v1";
const QUERY_COUNT: usize = 30;
const TIMEOUT: Duration = Duration::from_secs(20);
type Ticket = (Item, ItemId, ItemRevision, ProducerEpoch);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let workers = arguments
        .first()
        .map_or(Ok(1), |value| value.parse::<usize>())?;
    let noise = arguments
        .get(1)
        .map_or(Ok(900), |value| value.parse::<usize>())?;
    let cancel = arguments.get(2).is_some_and(|value| value == "cancel");
    let search_workers = match arguments.get(3) {
        Some(value) => value.parse::<usize>()?,
        None => thread::available_parallelism()?.get(),
    };
    if !(1..=3).contains(&workers) || noise == 0 || noise > 9_000 {
        return Err("workers must be 1..=3 and noise must be 1..=9000".into());
    }
    let search_workers =
        NonZeroUsize::new(search_workers).ok_or("search workers must be greater than zero")?;

    let rss_stop = Arc::new(AtomicBool::new(false));
    let rss_peak = Arc::new(AtomicUsize::new(0));
    let rss_sampler = sample_rss(Arc::clone(&rss_stop), Arc::clone(&rss_peak));
    let started = Instant::now();
    let engine = Engine::new_indexed(config(search_workers), RomanKanaExpander::standard())?;
    let outcomes = Arc::new(Mutex::new(Vec::with_capacity(noise + 1)));
    let admissions = Arc::new(Mutex::new(HashMap::<ItemRevision, Instant>::new()));
    let mut lanes = Vec::with_capacity(workers);
    let mut provider_init_us = Vec::with_capacity(workers);
    for lane in 0..workers {
        let source = engine.create_source(format!("pool-{lane}"))?;
        let init_started = Instant::now();
        // Isolate pool placement from P05's stem cache in this comparison.
        let provider =
            reading::JapaneseReadingProvider::with_cache_limits(0, 0).map_err(io::Error::other)?;
        provider_init_us.push(init_started.elapsed().as_micros());
        let observed = Arc::clone(&outcomes);
        let admitted = Arc::clone(&admissions);
        let queue = EnrichmentQueue::new_with_outcome_observer(
            source.clone(),
            provider,
            move |id, revision, _, outcome| {
                let elapsed = admitted
                    .lock()
                    .expect("admissions")
                    .get(&revision)
                    .map(Instant::elapsed);
                observed
                    .lock()
                    .expect("outcomes")
                    .push((outcome, elapsed, id.key() == "target"));
            },
        )?;
        lanes.push((source, queue, Vec::<Ticket>::new()));
    }
    let baseline_rss_kib = current_rss_kib();

    let mut original_batch_us = Vec::new();
    for (lane, (source, _, tickets)) in lanes.iter_mut().enumerate() {
        let items = (0..noise)
            .filter(|index| index % workers == lane)
            .map(noise_item)
            .chain((lane == 0).then(target_item))
            .collect::<Vec<_>>();
        for chunk in items.chunks(256) {
            let batch = chunk.iter().cloned().fold(Batch::new(), Batch::upsert);
            let batch_started = Instant::now();
            let (_, epoch, revisions) = source.apply_batch_with_item_revisions(batch)?;
            original_batch_us.push(batch_started.elapsed().as_micros());
            if revisions.len() != chunk.len() {
                return Err("original registration returned an incomplete ticket batch".into());
            }
            for (item, (id, revision)) in chunk.iter().cloned().zip(revisions) {
                if id.key() != item.key() {
                    return Err("original ticket order differed from submitted items".into());
                }
                tickets.push((item, id, revision, epoch));
            }
        }
        source.set_state(SourceState::Ready)?;
    }
    let originals_ready_us = started.elapsed().as_micros();
    let target_id = ItemId::new(lanes[0].0.id().clone(), "target");
    let initial_revision = engine.set_query("konkai")?;
    wait_snapshot(&engine, |snapshot| {
        snapshot.query_revision() == initial_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot.known_items() == noise + 1
    })?;
    if engine
        .latest_snapshot()?
        .results()
        .iter()
        .any(|result| result.item_id() == &target_id)
    {
        return Err("target was readable before provider work".into());
    }

    let reading_started = Instant::now();
    let first_correct_us = Arc::new(AtomicU64::new(0));
    let watcher_done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let watched_engine = engine.clone();
        let watched_target = target_id.clone();
        let found = Arc::clone(&first_correct_us);
        let done = Arc::clone(&watcher_done);
        thread::spawn(move || {
            while !done.load(Ordering::Acquire) && reading_started.elapsed() < TIMEOUT {
                if watched_engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot
                        .results()
                        .iter()
                        .any(|result| result.item_id() == &watched_target)
                }) {
                    found.store(
                        reading_started.elapsed().as_micros() as u64,
                        Ordering::Release,
                    );
                    break;
                }
                thread::sleep(Duration::from_micros(100));
            }
        })
    };
    let query_task = {
        let queried_engine = engine.clone();
        thread::spawn(move || -> Result<Vec<u128>, String> {
            let mut latencies = Vec::with_capacity(QUERY_COUNT);
            for _ in 0..QUERY_COUNT {
                let query_started = Instant::now();
                let revision = queried_engine
                    .set_query("konkai")
                    .map_err(|error| error.to_string())?;
                let deadline = Instant::now() + TIMEOUT;
                loop {
                    let snapshot = queried_engine
                        .latest_snapshot()
                        .map_err(|error| error.to_string())?;
                    if snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                        && snapshot.known_items() == noise + 1
                    {
                        latencies.push(query_started.elapsed().as_micros());
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err("concurrent query did not complete".to_owned());
                    }
                    thread::sleep(Duration::from_micros(100));
                }
                thread::sleep(Duration::from_millis(1));
            }
            Ok(latencies)
        })
    };

    let mut admission_us = Vec::with_capacity(noise + 1);
    let max_lane = lanes.iter().map(|lane| lane.2.len()).max().unwrap_or(0);
    for index in 0..max_lane {
        for (_, queue, tickets) in &mut lanes {
            if let Some((item, id, revision, epoch)) = tickets.get(index) {
                admissions
                    .lock()
                    .expect("admissions")
                    .insert(*revision, Instant::now());
                let sent_at = Instant::now();
                queue.enqueue_registered_blocking_owned(
                    item.clone(),
                    id.clone(),
                    *revision,
                    *epoch,
                )?;
                admission_us.push(sent_at.elapsed().as_micros());
            }
        }
    }

    let drain_started = Instant::now();
    let mut final_states = Vec::with_capacity(workers);
    for (_, queue, _) in lanes {
        if cancel {
            queue.cancel_shutdown()?;
        } else {
            final_states.push(queue.shutdown_report()?);
        }
    }
    let drain_us = drain_started.elapsed().as_micros();
    let query_us = query_task.join().map_err(|_| "query task panicked")??;
    let final_revision = engine.set_query("konkai")?;
    wait_snapshot(&engine, |snapshot| {
        snapshot.query_revision() == final_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot.known_items() == noise + 1
    })?;
    watcher_done.store(true, Ordering::Release);
    watcher.join().map_err(|_| "target watcher panicked")?;
    let target_visible = engine
        .latest_snapshot()?
        .results()
        .iter()
        .any(|result| result.item_id() == &target_id);
    if !cancel && !target_visible {
        return Err("target missing after every worker drained".into());
    }
    let observed = outcomes.lock().expect("outcomes");
    let mut outcome_counts = HashMap::<&'static str, usize>::new();
    let mut completion_us = Vec::with_capacity(observed.len());
    let mut target_added = false;
    for (outcome, elapsed, is_target) in observed.iter() {
        let label = match outcome {
            EnrichmentOutcome::Added => "added",
            EnrichmentOutcome::UnknownReading => "unknown",
            EnrichmentOutcome::Stale => "stale",
            EnrichmentOutcome::Limited => "limited",
            EnrichmentOutcome::RegistrationRejected => "rejected",
            EnrichmentOutcome::ProviderFailed => "provider_failed",
            EnrichmentOutcome::Cancelled => "cancelled",
        };
        *outcome_counts.entry(label).or_default() += 1;
        target_added |= *is_target && *outcome == EnrichmentOutcome::Added;
        if let Some(elapsed) = elapsed {
            completion_us.push(elapsed.as_micros());
        }
    }
    if observed.len() != noise + 1 || (!cancel && !target_added) {
        return Err(format!(
            "{} outcomes for {} tickets; target added: {target_added}",
            observed.len(),
            noise + 1
        )
        .into());
    }
    drop(observed);
    let memory = engine.memory_diagnostics()?;
    rss_stop.store(true, Ordering::Release);
    rss_sampler.join().map_err(|_| "RSS sampler panicked")?;
    let mut query_latency = query_us.clone();
    let mut query_tail = query_us.clone();
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "sample",
            "workers": workers,
            "search_workers": search_workers.get(),
            "noise": noise,
            "cancel": cancel,
            "machine_cores": thread::available_parallelism().map(NonZeroUsize::get).unwrap_or(0),
            "provider_init_us": provider_init_us,
            "originals_ready_us": originals_ready_us,
            "original_batch_p95_us": p95(&mut original_batch_us),
            "admission_p95_us": p95(&mut admission_us),
            "reading_completion_p95_us": p95(&mut completion_us),
        "query_complete_p95_us": p95(&mut query_latency),
        "query_complete_p99_us": p99(&mut query_tail),
            "query_complete_us": query_us,
            "first_correct_snapshot_us": first_correct_us.load(Ordering::Acquire),
            "drain_us": drain_us,
            "target_visible": target_visible,
            "outcomes": outcome_counts,
            "final_states": final_states.iter().map(|state| format!("{state:?}")).collect::<Vec<_>>(),
            "engine_counted_payload_bytes": memory.counted_payload_bytes(),
            "baseline_rss_kib": baseline_rss_kib,
            "rss_sampled_peak_kib": rss_peak.load(Ordering::Acquire),
            "rss_sample_cadence_ms": 20,
            "rss_excludes_short_spikes": true,
        "prototype_sources_per_worker": true,
        "stem_cache": "disabled",
        })
    )?;
    engine.shutdown()?;
    Ok(())
}

fn config(worker_count: NonZeroUsize) -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(50).expect("result limit"),
        worker_count,
        ..EngineConfig::default()
    }
}

fn noise_item(index: usize) -> Item {
    let stem = format!("消化器内科診療記録第{index:04}号");
    Item::new(format!("noise-{index:04}"))
        .field("stem", stem.clone())
        .field("name", format!("{stem}.txt"))
        .field("path", format!("medical/{stem}.txt"))
}

fn target_item() -> Item {
    Item::new("target")
        .field("stem", "今回")
        .field("name", "今回.txt")
        .field("path", "medical/今回.txt")
}

fn wait_snapshot(
    engine: &Engine,
    predicate: impl Fn(&kasane_engine::Snapshot) -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let snapshot = engine.latest_snapshot()?;
        if predicate(&snapshot) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("reading pool snapshot timed out".into());
        }
        thread::sleep(Duration::from_micros(100));
    }
}

fn p95(values: &mut [u128]) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() * 95 / 100).min(values.len() - 1)])
}

fn p99(values: &mut [u128]) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() * 99 / 100).min(values.len() - 1)])
}

fn current_rss_kib() -> usize {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output();
    output
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

fn sample_rss(stop: Arc<AtomicBool>, peak: Arc<AtomicUsize>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            peak.fetch_max(current_rss_kib(), Ordering::AcqRel);
            thread::sleep(Duration::from_millis(20));
        }
        peak.fetch_max(current_rss_kib(), Ordering::AcqRel);
    })
}
