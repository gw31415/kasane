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
    let (unique_stems, warm_passes) = match workload {
        "repeat" => (100, 9),
        "unique" => (900, 0),
        _ => return Err("workload must be repeat or unique".into()),
    };
    let provider = match mode.as_str() {
        "off" => reading::JapaneseReadingProvider::with_cache_limits(0, 0),
        "on" => reading::JapaneseReadingProvider::with_cache_limits(4_096, 4 * 1024 * 1024),
        _ => return Err("mode must be on or off".into()),
    }
    .map_err(io::Error::other)?;
    let provider_version = provider.identity().version().to_owned();
    let rss_after_init_kib = current_rss_kib();
    let field = FieldId::new("stem");
    let stems = (0..unique_stems)
        .map(|index| format!("消化器内科診療記録第{index:03}号"))
        .collect::<Vec<_>>();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let mut cold_ns = Vec::with_capacity(unique_stems);
    let cold_started = Instant::now();
    for (index, stem) in stems.iter().enumerate() {
        let call_started = Instant::now();
        let representations = provider.representations(CandidateText::new(&field, index, stem))?;
        cold_ns.push(call_started.elapsed().as_nanos());
        hash_output(&mut hash, &representations, index)?;
    }
    let cold_total_us = cold_started.elapsed().as_micros();
    let stats_after_cold = provider.cache_diagnostics().map_err(io::Error::other)?;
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
    let stats_after_warm = provider.cache_diagnostics().map_err(io::Error::other)?;
    let rss_after_warm_kib = current_rss_kib();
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
        "warm_passes": warm_passes,
            "cold_call_p95_ns": p95(&mut cold_ns),
            "warm_call_p95_ns": p95(&mut warm_ns),
            "cold_total_us": cold_total_us,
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
