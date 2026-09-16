//! Isolated per-process cost of indexing an immediate-parent reading on files.
//! The two modes retain identical original fields and use no Migemo dictionary.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateEvaluation, CandidateText, Coverage, Engine, EngineConfig, FieldId, Item,
    ItemId, RepresentationProvider, RepresentationState, RomanKanaExpander, SearchProfile,
    SourceState,
};
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let mode = arguments.first().map_or("original", String::as_str);
    if !matches!(mode, "original" | "parent-reading") {
        return Err("mode must be original or parent-reading".into());
    }
    let count: usize = arguments.get(1).map_or(Ok(10_000), |value| value.parse())?;
    if count == 0 || count > 100_000 {
        return Err("count must be between 1 and 100000".into());
    }
    let profile = SearchProfile::default()
        .field_cost("stem", 0)
        .field_cost("name", 2)
        .field_cost("parent", 6)
        .field_cost("path", 8)
        .protect_original_exact("stem");
    let config = EngineConfig {
        profile,
        result_limit: NonZeroUsize::new(20).expect("nonzero result limit"),
        ..EngineConfig::default()
    };
    let engine = Engine::new_indexed(config, RomanKanaExpander::standard())?;
    let source = engine.create_source("parent-corpus")?;
    let provider = if mode == "parent-reading" {
        Some(reading::JapaneseReadingProvider::new().map_err(io::Error::other)?)
    } else {
        None
    };
    if let Some(provider) = &provider {
        source.set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )?;
    }

    let parent = "消化器内科";
    let parent_field = FieldId::new("parent");
    let mut batch = Batch::new();
    let mut generated_representations = 0;
    let mut analysis_us = 0;
    let mut register_us = 0;
    for index in 0..count {
        let name = format!("notes-{index:06}.txt");
        let mut item = Item::new(format!("item-{index:06}"))
            .field("stem", format!("notes-{index:06}"))
            .field("name", name.clone())
            .field("path", format!("{parent}/{name}"))
            .field("parent", parent);
        if let Some(provider) = &provider {
            let started = Instant::now();
            let representations =
                provider.representations(CandidateText::new(&parent_field, 0, parent))?;
            analysis_us += started.elapsed().as_micros();
            generated_representations += representations.len();
            for representation in representations {
                item = item.representation(representation);
            }
        }
        batch = batch.upsert(item);
        if (index + 1) % 4_096 == 0 || index + 1 == count {
            let started = Instant::now();
            source.apply_batch(batch)?;
            register_us += started.elapsed().as_micros();
            batch = Batch::new();
        }
    }
    let ready_revision = source.set_state(SourceState::Ready)?;
    let memory = engine.memory_diagnostics()?;
    let rss_after_registration_kib = current_rss_kib();
    let cache = provider
        .as_ref()
        .map(|provider| provider.parent_cache_diagnostics())
        .transpose()
        .map_err(io::Error::other)?;

    let started = Instant::now();
    let revision = engine.set_query("shoukakinaika")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let snapshot = loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision
            && snapshot.store_revision() >= ready_revision
            && snapshot.coverage() == Coverage::Complete
        {
            break snapshot;
        }
        if Instant::now() >= deadline {
            return Err("parent corpus query did not complete".into());
        }
        thread::sleep(Duration::from_millis(1));
    };
    let query_complete_us = started.elapsed().as_micros();
    let first_id = ItemId::new(source.id().clone(), "item-000000");
    let first_reached = matches!(
        engine.diagnose_candidate(&first_id, revision)?.evaluation,
        CandidateEvaluation::Matched { .. }
    );
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": "kasane.parent-corpus.v1",
            "type": "sample",
            "mode": mode,
            "candidate_count": count,
            "provider_version": provider.as_ref().map(|provider| provider.identity().version()),
            "generated_representations": generated_representations,
            "analysis_us": analysis_us,
            "register_us": register_us,
            "memory_derived_text_bytes": memory.derived_text_capacity_bytes,
            "memory_origin_span_bytes": memory.origin_span_capacity_bytes,
            "memory_index_posting_bytes": memory.index_posting_payload_bytes,
            "memory_cache_entry_bytes": memory.cache_entry_payload_bytes,
            "prepared_representations_total": memory.prepared_representations_total,
            "prepared_representations_distinct": memory.prepared_representations_distinct,
            "parent_intern_hits": memory.parent_representation_intern_hits,
            "parent_intern_misses": memory.parent_representation_intern_misses,
            "parent_intern_evictions": memory.parent_representation_intern_evictions,
            "memory_counted_payload_bytes": memory.counted_payload_bytes(),
            "rss_after_registration_kib": rss_after_registration_kib,
            "rss_is_sampled_not_peak": true,
            "parent_cache_hits": cache.map(|stats| stats.hits),
            "parent_cache_misses": cache.map(|stats| stats.misses),
            "parent_cache_retained_payload_lower_bound": cache.map(|stats| stats.retained_payload_bytes_lower_bound),
            "query_complete_us": query_complete_us,
            "query_matched_items": snapshot.matched_items(),
            "query_first_reached": first_reached,
            "query_priority_items": snapshot.diagnostics().priority_items,
            "query_limitations": snapshot.limitations().len(),
        })
    )?;
    engine.shutdown()?;
    Ok(())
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
