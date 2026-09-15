//! P06: use the same file walker as the CLI to compare full-directory and
//! bounded round-robin enumeration on one synthetic tree.

#[path = "../src/walk.rs"]
#[allow(dead_code, unused_imports)]
mod walk;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{Batch, Engine, EngineConfig, Item, RomanKanaExpander, SourceState};
use serde_json::json;

const SCHEMA: &str = "kasane.walk-schedule.v1";
const TARGET: &str = "sibling-a/desired.txt";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let root = arguments
        .first()
        .map(PathBuf::from)
        .ok_or("fixture root required")?;
    let mode = arguments.get(1).map_or("full", String::as_str);
    let stop_after = arguments
        .get(2)
        .map_or(Ok(0), |value| value.parse::<usize>())?;
    let options = match mode {
        "full" => walk::WalkOptions::full_directory(),
        "round-robin" => walk::WalkOptions::round_robin(),
        _ => return Err("mode must be full or round-robin".into()),
    };
    let root_order = fs::read_dir(&root)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_dir())
                .map(|_| entry)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let engine = Engine::new_indexed(EngineConfig::default(), RomanKanaExpander::standard())?;
    let source = engine.create_source("walk")?;
    let started = Instant::now();
    let mut pending = Vec::with_capacity(256);
    let mut first_visit_by_depth_us = HashMap::<usize, u128>::new();
    let mut first_sibling_visit_us = None;
    let mut first_sibling_registration_us = None;
    let mut batch_registration_us = Vec::new();
    let mut visit_count = 0;
    let mut stop_requested_at = None;
    let mut registration_error = None;
    let stats = walk::walk_files(
        &root,
        options,
        || false,
        |relative| {
            first_visit_by_depth_us
                .entry(relative.components().count().saturating_sub(1))
                .or_insert_with(|| started.elapsed().as_micros());
            if relative == Path::new(TARGET) {
                first_sibling_visit_us = Some(started.elapsed().as_micros());
            }
        },
        |relative| {
            visit_count += 1;
            let name = relative
                .file_name()
                .unwrap_or(relative.as_os_str())
                .to_string_lossy()
                .into_owned();
            let stem = relative
                .file_stem()
                .unwrap_or(relative.as_os_str())
                .to_string_lossy()
                .into_owned();
            let item = Item::new(relative.clone().into_os_string())
                .field("stem", stem)
                .field("name", name)
                .field("path", relative.to_string_lossy().into_owned());
            if relative == Path::new(TARGET) {
                match source.upsert(item) {
                    Ok(_) => first_sibling_registration_us = Some(started.elapsed().as_micros()),
                    Err(error) => {
                        registration_error = Some(error.to_string());
                        return false;
                    }
                }
            } else {
                pending.push(item);
                if pending.len() >= 256 {
                    let batch = std::mem::take(&mut pending)
                        .into_iter()
                        .fold(Batch::new(), Batch::upsert);
                    let batch_started = Instant::now();
                    if let Err(error) = source.apply_batch(batch) {
                        registration_error = Some(error.to_string());
                        return false;
                    }
                    batch_registration_us.push(batch_started.elapsed().as_micros());
                }
            }
            if stop_after > 0 && visit_count >= stop_after {
                stop_requested_at = Some(Instant::now());
                false
            } else {
                true
            }
        },
    )?;
    if let Some(error) = registration_error {
        return Err(error.into());
    }
    let walk_return_us = started.elapsed().as_micros();
    let stop_response_us = stop_requested_at.map(|request| request.elapsed().as_micros());
    if !stats.cancelled && !pending.is_empty() {
        let batch = std::mem::take(&mut pending)
            .into_iter()
            .fold(Batch::new(), Batch::upsert);
        let batch_started = Instant::now();
        source.apply_batch(batch)?;
        batch_registration_us.push(batch_started.elapsed().as_micros());
    }
    if !stats.cancelled {
        source.set_state(SourceState::Ready)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot = engine.latest_snapshot()?;
            if snapshot.known_items() == stats.visited_files {
                break;
            }
            if Instant::now() >= deadline {
                return Err("walker did not register every visited file".into());
            }
            thread::sleep(Duration::from_micros(100));
        }
    }
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "schema": SCHEMA,
            "type": "sample",
            "mode": mode,
            "root_order": root_order,
            "stop_after": stop_after,
            "visited_files": stats.visited_files,
            "skipped_unreadable": stats.skipped_unreadable,
            "cancelled": stats.cancelled,
            "peak_open_directories": stats.peak_open_directories,
            "enumerate_elapsed_us": stats.enumerate_elapsed.as_micros(),
            "visit_elapsed_us": stats.visit_elapsed.as_micros(),
        "walk_return_us": walk_return_us,
        "stop_response_us": stop_response_us,
            "first_visit_by_depth_us": first_visit_by_depth_us,
            "first_sibling_visit_us": first_sibling_visit_us,
            "first_sibling_registration_us": first_sibling_registration_us,
            "registration_batch_count": batch_registration_us.len(),
            "registration_batch_p95_us": p95(&mut batch_registration_us),
        })
    )?;
    engine.shutdown()?;
    Ok(())
}

fn p95(values: &mut [u128]) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() * 95 / 100).min(values.len() - 1)])
}
