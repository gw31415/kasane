//! Fixed-corpus first-correct-snapshot comparison for reading priority hints.
//! The corpus uses the sample CLI's actual provider. Timing covers query
//! submission through the engine snapshot, not terminal rendering.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateText, Coverage, Engine, EngineConfig, FieldId, Item, ItemId,
    RepresentationProvider, RepresentationState, RomanKanaExpander, SearchProfile, SourceState,
    TypoConfig,
};
use serde_json::json;

const NOISE_PER_PREFIX: usize = 1_200;
const CANDIDATE_COUNT: usize = 2 * NOISE_PER_PREFIX + 2;
const SCHEMA: &str = "kasane.reading-priority.v1";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let provider = reading::JapaneseReadingProvider::new().map_err(io::Error::other)?;
    let stem_field = FieldId::new("stem");
    let targets = [
        (
            "z-konkai",
            "今回",
            provider.representations(CandidateText::new(&stem_field, 0, "今回"))?,
        ),
        (
            "z-mixed",
            "東京CT",
            provider.representations(CandidateText::new(&stem_field, 0, "東京CT"))?,
        ),
    ];
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "config",
            "noise_per_prefix": NOISE_PER_PREFIX,
            "candidate_count": CANDIDATE_COUNT,
            "provider": provider.identity().version(),
            "snapshot": "all originals and provider readings registered before query",
            "measurement": "set_query to first engine snapshot containing target",
        })
    )?;

    for sample in 0..3 {
        for indexed in [false, true] {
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
            let mut batch = Batch::new();
            for number in 0..NOISE_PER_PREFIX {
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
            for (key, stem, representations) in &targets {
                let mut item = Item::new(*key)
                    .field("stem", *stem)
                    .field("path", format!("target/{stem}.txt"));
                for representation in representations {
                    item = item.representation(representation.clone());
                }
                batch = batch.upsert(item);
            }
            source.apply_batch(batch)?;
            let ready = source.set_state(SourceState::Ready)?;
            wait_until(&engine, Duration::from_secs(15), |snapshot| {
                snapshot.store_revision() >= ready && snapshot.known_items() == CANDIDATE_COUNT
            })?;

            for (query, target) in [("ko", "z-konkai"), ("toukyouCT", "z-mixed")] {
                let target_id = ItemId::new(source.id().clone(), target);
                engine.watch_candidate_timing(Some(&target_id))?;
                let started = Instant::now();
                let revision = engine.set_query(query)?;
                wait_until(&engine, Duration::from_secs(15), |snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot
                            .results()
                            .iter()
                            .any(|result| result.item_id() == &target_id)
                })?;
                let first_target_us = started.elapsed().as_micros();
                wait_until(&engine, Duration::from_secs(15), |snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                        && snapshot.evaluated_items() == CANDIDATE_COUNT
                })?;
                let snapshot = engine.latest_snapshot()?;
                if !snapshot.limitations().is_empty() {
                    return Err(format!("{query} had incomplete search").into());
                }
                let diagnostic = engine.diagnose_candidate(&target_id, revision)?;
                let rank = snapshot
                    .results()
                    .iter()
                    .position(|result| result.item_id() == &target_id);
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    json!({
                        "schema": SCHEMA,
                        "type": "task",
                        "sample": sample,
                        "mode": if indexed { "indexed" } else { "full-scan" },
                        "query": query,
                        "target": target,
                        "priority_at_query_start": diagnostic.priority_at_query_start,
                        "first_target_snapshot_us": first_target_us,
                        "diagnostic_first_snapshot_us": diagnostic.timing.and_then(|timing| timing.first_snapshot).map(|duration| duration.as_micros()),
                        "complete_query_us": snapshot.diagnostics().query_elapsed.as_micros(),
                        "rank": rank,
                        "known_items": snapshot.known_items(),
                        "evaluated_items": snapshot.evaluated_items(),
                        "candidate_index_version": snapshot.versions().candidate_index(),
                    })
                )?;
            }
            engine.shutdown()?;
        }
    }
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

fn wait_until(
    engine: &Engine,
    timeout: Duration,
    mut predicate: impl FnMut(&kasane_engine::Snapshot) -> bool,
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
