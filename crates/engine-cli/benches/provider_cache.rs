//! P05 fixed-stem comparison of the actual CLI reading provider with a
//! disabled or bounded per-provider parsing cache. Origin spans are rebuilt
//! for every CandidateText, including cache hits.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::process::Command;
use std::time::Instant;

use kasane_engine::{CandidateText, FieldId, RepresentationProvider};
use serde_json::json;

const SCHEMA: &str = "kasane.provider-cache.v1";
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let mode = arguments
        .first()
        .cloned()
        .unwrap_or_else(|| "off".to_owned());
    let workload = arguments.get(1).map_or("repeat", String::as_str);
    let (unique_stems, warm_passes, mixed, parent, long_tail) = match workload {
        "repeat" => (100, 9, false, false, false),
        "unique" => (900, 0, false, false, false),
        "mixed-repeat" => (100, 9, true, false, false),
        "mixed-unique" => (900, 0, true, false, false),
        "parent-repeat" => (900, 0, false, true, false),
        "long-tail" => (100, 9, false, false, true),
        _ => {
            return Err(
                "workload must be repeat, unique, mixed-repeat, mixed-unique, parent-repeat, or long-tail"
                    .into(),
            );
        }
    };
    let provider = match mode.as_str() {
        "off" => reading::JapaneseReadingProvider::with_cache_limits(0, 0),
        "on" => reading::JapaneseReadingProvider::with_cache_limits(4_096, 4 * 1024 * 1024),
        _ => return Err("mode must be on or off".into()),
    }
    .map_err(io::Error::other)?;
    let provider_version = provider.identity().version().to_owned();
    let rss_after_init_kib = current_rss_kib();
    let field = FieldId::new(if parent { "parent" } else { "stem" });
    let stems = (0..unique_stems)
        .map(|index| {
            if parent {
                "消化器内科".to_owned()
            } else if long_tail {
                format!("今回{}消化器内科診療記録第{index:03}号", "x".repeat(520))
            } else if mixed {
                format!("今回𪚥内科診療記録第{index:03}号")
            } else {
                format!("消化器内科診療記録第{index:03}号")
            }
        })
        .collect::<Vec<_>>();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let mut cold_ns = Vec::with_capacity(unique_stems);
    let mut cold_mixed_paths = 0;
    let mut cold_representation_count = 0;
    let mut cold_representation_text_bytes = 0;
    let mut cold_origin_spans = 0;
    let mut first_candidate_origin_counts = Vec::new();
    let cold_started = Instant::now();
    for (index, stem) in stems.iter().enumerate() {
        let call_started = Instant::now();
        let representations = provider.representations(CandidateText::new(&field, index, stem))?;
        cold_ns.push(call_started.elapsed().as_nanos());
        cold_mixed_paths += usize::from(representations.iter().any(|representation| {
            representation.text().contains('𪚥') && representation.text() != stem
        }));
        cold_representation_count += representations.len();
        cold_representation_text_bytes += representations
            .iter()
            .map(|representation| representation.text().len())
            .sum::<usize>();
        cold_origin_spans += representations
            .iter()
            .map(|representation| representation.origins().len())
            .sum::<usize>();
        if index == 0 {
            first_candidate_origin_counts = representations
                .iter()
                .map(|representation| representation.origins().len())
                .collect();
        }
        hash_output(&mut hash, &representations, index)?;
    }
    let cold_total_us = cold_started.elapsed().as_micros();
    let stats_after_cold = if parent {
        provider.parent_cache_diagnostics()
    } else {
        provider.cache_diagnostics()
    }
    .map_err(io::Error::other)?;
    let rss_after_cold_kib = current_rss_kib();
    let mut warm_ns = Vec::with_capacity(unique_stems * warm_passes);
    let warm_started = Instant::now();
    for pass in 0..warm_passes {
        for (index, stem) in stems.iter().enumerate() {
            let value_index = (pass + 1) * unique_stems + index;
            let call_started = Instant::now();
            let representations =
                provider.representations(CandidateText::new(&field, value_index, stem))?;
            warm_ns.push(call_started.elapsed().as_nanos());
            hash_output(&mut hash, &representations, value_index)?;
        }
    }
    let warm_total_us = warm_started.elapsed().as_micros();
    let stats_after_warm = if parent {
        provider.parent_cache_diagnostics()
    } else {
        provider.cache_diagnostics()
    }
    .map_err(io::Error::other)?;
    let rss_after_warm_kib = current_rss_kib();
    let selection = provider.selection_diagnostics();
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "sample",
        "mode": mode,
        "workload": workload,
        "provider_version": provider_version,
        "unique_stems": unique_stems,
        "candidate_fields": unique_stems,
        "distinct_input_texts": if parent { 1 } else { unique_stems },
        "warm_passes": warm_passes,
            "cold_call_p95_ns": p95(&mut cold_ns),
            "warm_call_p95_ns": p95(&mut warm_ns),
            "cold_total_us": cold_total_us,
            "cold_mixed_paths": cold_mixed_paths,
            "cold_representation_count": cold_representation_count,
            "cold_representation_text_bytes": cold_representation_text_bytes,
            "cold_origin_spans": cold_origin_spans,
            "first_candidate_origin_counts": first_candidate_origin_counts,
            "warm_total_us": warm_total_us,
            "output_checksum": hash.finish(),
            "hits_after_cold": stats_after_cold.hits,
            "misses_after_cold": stats_after_cold.misses,
            "hits_after_warm": stats_after_warm.hits,
            "misses_after_warm": stats_after_warm.misses,
            "cache_evictions": stats_after_warm.evictions,
            "cache_entries": stats_after_warm.entries,
            "cache_retained_payload_bytes_lower_bound": stats_after_warm.retained_payload_bytes_lower_bound,
            "rss_after_init_kib": rss_after_init_kib,
            "rss_after_cold_kib": rss_after_cold_kib,
            "rss_after_warm_kib": rss_after_warm_kib,
            "rss_is_sampled_not_peak": true,
            "long_field_values": selection.long_field_values,
            "field_regions_limited": selection.field_regions_limited,
            "representations_omitted": selection.representations_omitted,
            "han_windows_omitted": selection.han_windows_omitted,
            "oversize_graphemes_omitted": selection.oversize_graphemes_omitted,
            "span_heavy_paths_skipped": selection.span_heavy_paths_skipped,
        })
    )?;
    Ok(())
}

fn hash_output(
    hash: &mut impl Hasher,
    representations: &[kasane_engine::RepresentationInput],
    value_index: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    if representations.is_empty() {
        return Err("known medical stem did not receive a reading".into());
    }
    for representation in representations {
        format!("{:?}", representation.kind()).hash(hash);
        representation.text().hash(hash);
        for origin in representation.origins() {
            if origin.value_index() != value_index {
                return Err("cache hit reused an origin from another candidate".into());
            }
            origin.source_byte_range().hash(hash);
            origin.representation_byte_range().hash(hash);
            origin.value_index().hash(hash);
        }
    }
    Ok(())
}

fn p95(values: &mut [u128]) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() * 95 / 100).min(values.len() - 1)])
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
