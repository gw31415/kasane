use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kasane_engine::{Batch, Coverage, Engine, EngineConfig, Item, LiteralOnly, SourceState};

const SCHEMA: &str = "kasane.field-views.v1";
const BATCH_SIZE: usize = 4_000;

#[derive(Clone, Copy)]
enum Mode {
    Full,
    Indexed,
}

impl Mode {
    fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        match std::env::var("KASANE_FIELD_VIEW_MODE")
            .unwrap_or_else(|_| "full".to_owned())
            .as_str()
        {
            "full" => Ok(Self::Full),
            "indexed" => Ok(Self::Indexed),
            other => Err(format!("unknown KASANE_FIELD_VIEW_MODE {other:?}").into()),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Indexed => "indexed",
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sizes = parse_sizes()?;
    let samples = parse_usize("KASANE_FIELD_VIEW_SAMPLES", 3)?;
    let mode = Mode::from_env()?;
    let mut output = BufWriter::new(io::stdout().lock());

    for count in sizes {
        for sample in 0..samples {
            let config = EngineConfig {
                result_limit: NonZeroUsize::new(20).expect("constant is non-zero"),
                ..EngineConfig::default()
            };
            let engine = match mode {
                Mode::Full => Engine::new(config, LiteralOnly)?,
                Mode::Indexed => Engine::new_indexed(config, LiteralOnly)?,
            };
            let subscription = engine.subscribe()?;
            let source = engine.create_source("field-views")?;

            let ingest_started = Instant::now();
            for start in (0..count).step_by(BATCH_SIZE) {
                let end = (start + BATCH_SIZE).min(count);
                let mut batch = Batch::new();
                for index in start..end {
                    batch = batch.upsert(file_item(index));
                }
                source.apply_batch(batch)?;
            }
            source.set_state(SourceState::Ready)?;
            let ingest_us = ingest_started.elapsed().as_micros();
            let memory = engine.memory_diagnostics()?;
            let rss_kib =
                process_rss_kib().map_or_else(|| "null".to_owned(), |value| value.to_string());

            let query = format!("project-{:06}-検索-report", count - 1);
            let search_started = Instant::now();
            let revision = engine.submit_query(query)?.wait()?;
            let deadline = Instant::now() + Duration::from_secs(30);
            let snapshot = loop {
                let snapshot = engine.latest_snapshot()?;
                if snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                {
                    break snapshot;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("field-view benchmark timed out".into());
                }
                let _ = subscription.recv_timeout(remaining)?;
            };
            let search_us = search_started.elapsed().as_micros();
            let expected = format!(
                "root/{:06}/project-{:06}-検索-report.tar.gz",
                count - 1,
                count - 1
            );
            let target_found = snapshot
                .results()
                .first()
                .and_then(|result| result.item_id().key_utf8())
                == Some(expected.as_str());
            if !target_found {
                return Err("exact stem target was not first".into());
            }

            writeln!(
                output,
                "{{\"schema\":\"{SCHEMA}\",\"mode\":\"{}\",\"items\":{count},\"sample\":{sample},\"ingest_us\":{ingest_us},\"search_us\":{search_us},\"target_found\":{target_found},\"prepared_text_views_total\":{},\"prepared_text_storages_distinct\":{},\"original_text_capacity_bytes\":{},\"prepared_char_capacity_bytes\":{},\"corpus_header_payload_bytes\":{},\"counted_payload_bytes\":{},\"process_rss_kib\":{rss_kib}}}",
                mode.name(),
                memory.prepared_text_views_total,
                memory.prepared_text_storages_distinct,
                memory.original_text_capacity_bytes,
                memory.prepared_char_capacity_bytes,
                memory.corpus_header_payload_bytes,
                memory.counted_payload_bytes(),
            )?;
            engine.shutdown()?;
        }
    }
    Ok(())
}

fn file_item(index: usize) -> Item {
    let parent = format!("{index:06}");
    let stem = format!("project-{index:06}-検索-report");
    let name = format!("{stem}.tar.gz");
    let path = format!("root/{parent}/{name}");
    Item::new(path.clone())
        .field("stem", stem)
        .field("name", name)
        .field("path", path)
        .field("parent", parent)
        .field_values("extension", ["gz", "tar.gz"])
}

fn parse_sizes() -> Result<Vec<usize>, Box<dyn std::error::Error>> {
    std::env::var("KASANE_FIELD_VIEW_SIZES")
        .unwrap_or_else(|_| "10000".to_owned())
        .split(',')
        .map(|value| {
            let parsed = value.trim().parse::<usize>()?;
            if parsed == 0 {
                return Err("field-view sizes must be non-zero".into());
            }
            Ok(parsed)
        })
        .collect()
}

fn parse_usize(name: &str, default: usize) -> Result<usize, Box<dyn std::error::Error>> {
    let value = match std::env::var(name) {
        Ok(value) => value.parse::<usize>()?,
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => return Err(error.into()),
    };
    if value == 0 {
        return Err(format!("{name} must be non-zero").into());
    }
    Ok(value)
}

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
