use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use kasane_engine::{Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, SourceState};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let item_count = std::env::var("KASANE_BENCH_ITEMS")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(10_000);
    let top_k = std::env::var("KASANE_BENCH_TOP_K")
        .ok()
        .map(|value| value.parse::<NonZeroUsize>())
        .transpose()?
        .unwrap_or_else(|| {
            NonZeroUsize::new(if item_count >= 100_000 { 100 } else { 50 })
                .expect("benchmark Top-K is non-zero")
        });
    let engine = Engine::new(
        EngineConfig {
            result_limit: top_k,
            ..EngineConfig::default()
        },
        LiteralOnly,
    )?;
    let subscription = engine.subscribe()?;
    let source = engine.create_source("benchmark")?;

    let ingest_started = Instant::now();
    for start in (0..item_count).step_by(4_000) {
        let end = (start + 4_000).min(item_count);
        let mut batch = Batch::new();
        for index in start..end {
            batch = batch.upsert(
                Item::new(index.to_string())
                    .field("title", format!("project-{index:05}-検索-document.md"))
                    .field_values("keywords", ["rust", "editor", "search"]),
            );
        }
        source.apply_batch(batch)?;
    }
    source.set_state(SourceState::Ready)?;
    let ingest_elapsed = ingest_started.elapsed();

    let query_started = Instant::now();
    let revision = engine.set_query("project md")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let (first_result, completed) = loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision && !snapshot.results().is_empty() {
            let first = query_started.elapsed();
            if snapshot.coverage() == Coverage::Complete {
                break (first, query_started.elapsed());
            }
            loop {
                let snapshot = engine.latest_snapshot()?;
                if snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("benchmark search timed out".into());
                }
                subscription.recv_timeout(Duration::from_millis(100))?;
            }
            break (first, query_started.elapsed());
        }
        if Instant::now() >= deadline {
            return Err("benchmark search timed out".into());
        }
        subscription.recv_timeout(Duration::from_millis(100))?;
    };

    println!(
        "items={item_count} top_k={top_k} ingest_ms={:.3} first_result_ms={:.3} complete_ms={:.3}",
        ingest_elapsed.as_secs_f64() * 1_000.0,
        first_result.as_secs_f64() * 1_000.0,
        completed.as_secs_f64() * 1_000.0,
    );
    engine.shutdown()?;
    Ok(())
}
