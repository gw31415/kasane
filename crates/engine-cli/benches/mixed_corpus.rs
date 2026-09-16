//! Stress an ordered mixed Han/romaji query against many real IPADIC readings.
//! Most stems share a near medical reading but are intentionally nonmatches.
//! Compare the same file and manifest in separate pre/post-change worktrees.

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
    let count: usize = std::env::args()
        .nth(1)
        .map_or(Ok(10_000), |value| value.parse())?;
    if !(2..=100_000).contains(&count) {
        return Err("candidate count must be 2..=100000".into());
    }
    let query = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "消化器naika".to_owned());
    if query != "消化器naika" && query != "消化器nka" {
        return Err("query must be 消化器naika or 消化器nka".into());
    }
    let profile = SearchProfile::default()
        .field_cost("stem", 0)
        .field_cost("path", 8)
        .protect_original_exact("stem");
    let config = EngineConfig {
        profile,
        worker_count: NonZeroUsize::new(4).expect("four workers"),
        result_limit: NonZeroUsize::new(20).expect("nonzero result limit"),
        ..EngineConfig::default()
    };
    let engine = Engine::new_indexed(config, RomanKanaExpander::standard())?;
    let source = engine.create_source("mixed-corpus")?;
    let provider = reading::JapaneseReadingProvider::new().map_err(io::Error::other)?;
    source.set_representation_provider(
        provider.identity(),
        RepresentationState::Ready {
            generation: provider.identity().generation(),
        },
    )?;
    let field = FieldId::new("stem");
    let target_index = count / 2;
    let mut batch = Batch::new();
    let mut representations = 0usize;
    let mut analysis_us = 0u128;
    let mut registration_us = 0u128;
    for index in 0..count {
        let stem = if index == target_index {
            "消化器内科"
        } else {
            "消化器外科"
        };
        let key = format!("item-{index:06}");
        let started = Instant::now();
        let paths = provider.representations(CandidateText::new(&field, 0, stem))?;
        analysis_us += started.elapsed().as_micros();
        representations += paths.len();
        let mut item = Item::new(key)
            .field("stem", stem)
            .field("path", format!("fixture/{index:06}/{stem}.txt"));
        for path in paths {
            item = item.representation(path);
        }
        batch = batch.upsert(item);
        if (index + 1) % 4_096 == 0 || index + 1 == count {
            let started = Instant::now();
            source.apply_batch(batch)?;
            registration_us += started.elapsed().as_micros();
            batch = Batch::new();
        }
    }
    let ready_revision = source.set_state(SourceState::Ready)?;
    let memory = engine.memory_diagnostics()?;
    let rss_kib = current_rss_kib();
    let started = Instant::now();
    let revision = engine.set_query(&query)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let snapshot = loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision
            && snapshot.store_revision() >= ready_revision
            && snapshot.coverage() == Coverage::Complete
        {
            break snapshot;
        }
        if Instant::now() >= deadline {
            return Err("mixed corpus query did not complete".into());
        }
        thread::sleep(Duration::from_millis(1));
    };
    let complete_us = started.elapsed().as_micros();
    let target = ItemId::new(source.id().clone(), format!("item-{target_index:06}"));
    let diagnostic = engine.diagnose_candidate(&target, revision)?;
    let target_rank = match diagnostic.evaluation {
        CandidateEvaluation::Matched { rank, .. } => rank,
        _ => None,
    };
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": "kasane.mixed-corpus.v1",
            "type": "sample",
            "candidate_count": count,
            "worker_count": 4,
            "query": query,
            "target_stem": "消化器内科",
            "noise_stem": "消化器外科",
            "provider_version": provider.identity().version(),
            "generated_representations": representations,
            "analysis_us": analysis_us,
            "registration_us": registration_us,
            "rss_after_registration_kib": rss_kib,
            "rss_is_sampled_not_peak": true,
            "memory_counted_payload_bytes": memory.counted_payload_bytes(),
            "memory_derived_text_bytes": memory.derived_text_capacity_bytes,
            "memory_origin_span_bytes": memory.origin_span_capacity_bytes,
            "memory_corpus_header_bytes": memory.corpus_header_payload_bytes,
            "memory_worker_scratch_bytes": memory.worker_scratch_capacity_bytes,
            "query_complete_us": complete_us,
            "query_worker_score_us": snapshot.diagnostics().worker_score.as_micros(),
            "query_priority_items": snapshot.diagnostics().priority_items,
            "query_matched_items": snapshot.matched_items(),
            "query_target_rank": target_rank,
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
