//! Isolated allocator-request measurement for the pinned RustMigemo adapter.
//! Run in a separate process with KASANE_BENCH_DICTIONARY_PATH set. The loaded
//! delta includes the dictionary, duplicate safe-key trie, and romaji table.
//! Drop-released bytes separate adapter-owned allocations from one-time shared
//! romaji-table initialization. This is not a field-by-field capacity report
//! or process RSS.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use kasane_engine::{RomajiTable, RustMigemo};

#[global_allocator]
static BENCH_HEAP_ALLOC: dhat::Alloc = dhat::Alloc;

#[derive(Clone, Copy)]
struct HeapSample {
    current: usize,
    peak: usize,
    total: u64,
    blocks: u64,
}

impl HeapSample {
    fn capture() -> Self {
        let stats = dhat::HeapStats::get();
        Self {
            current: stats.curr_bytes,
            peak: stats.max_bytes,
            total: stats.total_bytes,
            blocks: stats.total_blocks,
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var_os("KASANE_BENCH_DICTIONARY_PATH")
        .ok_or("set KASANE_BENCH_DICTIONARY_PATH to a compact dictionary file")?;
    let file_bytes = fs::metadata(&path)?.len();
    let warm_romaji_table =
        std::env::var_os("KASANE_BENCH_WARM_ROMAJI_TABLE").is_some_and(|value| value == "1");
    if warm_romaji_table {
        drop(RomajiTable::standard());
    }
    let profile_path = std::env::var_os("KASANE_BENCH_HEAP_PROFILE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("dictionary-heap-{}.json", std::process::id()))
        });
    if let Some(parent) = profile_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _profiler = dhat::Profiler::builder()
        .file_name(profile_path)
        .trim_backtraces(Some(8))
        .build();

    let before = HeapSample::capture();
    let dictionary = RustMigemo::load(&path)?;
    std::hint::black_box(&dictionary);
    let loaded = HeapSample::capture();
    drop(dictionary);
    let released = HeapSample::capture();

    let mut output = io::stdout().lock();
    writeln!(
        output,
        "{{\"schema\":\"kasane.dictionary-memory.v1\",\"file_bytes\":{file_bytes},\"warm_romaji_table\":{warm_romaji_table},\"before_current_requested_bytes\":{},\"loaded_current_requested_bytes\":{},\"released_current_requested_bytes\":{},\"loaded_retained_delta_bytes\":{},\"drop_released_bytes\":{},\"released_delta_bytes\":{},\"load_peak_above_baseline_bytes\":{},\"transient_peak_above_loaded_bytes\":{},\"total_requested_delta_bytes\":{},\"allocation_blocks_delta\":{}}}",
        before.current,
        loaded.current,
        released.current,
        loaded.current.saturating_sub(before.current),
        loaded.current.saturating_sub(released.current),
        released.current.saturating_sub(before.current),
        loaded.peak.saturating_sub(before.current),
        loaded.peak.saturating_sub(loaded.current),
        loaded.total.saturating_sub(before.total),
        loaded.blocks.saturating_sub(before.blocks),
    )?;
    output.flush()?;
    Ok(())
}
