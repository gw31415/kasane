use std::collections::HashMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, Coverage, DictionarySegmentation, Engine, EngineConfig, Item, JapaneseExpander,
    QueryCompiler, ReadingVariants, RustMigemo, SourceState,
};
use rustmigemo::migemo::compact_dictionary_builder;

const DEFAULT_SAMPLES: usize = 50;

#[derive(Clone, Copy)]
struct Mode {
    name: &'static str,
    segmentation: DictionarySegmentation,
}

#[derive(Clone, Copy)]
struct Task {
    name: &'static str,
    query: &'static str,
    target: &'static str,
    relevant: bool,
}

const MODES: &[Mode] = &[
    Mode {
        name: "none",
        segmentation: DictionarySegmentation::NONE,
    },
    Mode {
        name: "two_part",
        segmentation: DictionarySegmentation::TWO_PART,
    },
    Mode {
        name: "lattice_default",
        segmentation: DictionarySegmentation::LATTICE,
    },
    Mode {
        name: "lattice_short_opt_in",
        segmentation: DictionarySegmentation::LATTICE.min_reading_chars(1),
    },
];

const TASKS: &[Task] = &[
    Task {
        name: "two_part",
        query: "syoukakinaika",
        target: "digestive",
        relevant: true,
    },
    Task {
        name: "three_part_short_middle",
        query: "toukyoutochou",
        target: "metropolitan",
        relevant: true,
    },
    Task {
        name: "reverse_order_negative",
        query: "toukyoutochou",
        target: "reversed",
        relevant: false,
    },
    Task {
        name: "short_total_guard",
        query: "tochou",
        target: "short",
        relevant: false,
    },
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = std::env::var("KASANE_SEGMENTATION_SAMPLES")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(DEFAULT_SAMPLES)
        .max(1);
    let bytes = fixture_dictionary();

    println!(
        "config samples={samples} tasks={} relevant_tasks=2 dense_reading_chars=8 dense_values_per_key=8",
        TASKS.len()
    );
    for mode in MODES {
        let compiler = QueryCompiler::new(
            RustMigemo::from_bytes(bytes.clone())?
                .with_reading_variants(ReadingVariants::NONE)
                .with_dictionary_segmentation(mode.segmentation),
        );
        let engine = fixture_engine(bytes.clone(), mode.segmentation)?;
        let mut recalled = 0usize;

        for task in TASKS {
            let mut compile_times = Vec::with_capacity(samples);
            let mut state_count = 0usize;
            let mut edge_count = 0usize;
            for _ in 0..samples {
                let started = Instant::now();
                let program = compiler.compile(task.query)?;
                compile_times.push(started.elapsed().as_nanos());
                state_count = program.state_count();
                edge_count = program.edge_count();
                black_box(program);
            }
            let reached = search_contains(&engine, task.query, task.target)?;
            if task.relevant && reached {
                recalled += 1;
            }
            println!(
                "task mode={} name={} reached={} relevant={} states={} edges={} compile_ns_p50={} compile_ns_p95={}",
                mode.name,
                task.name,
                reached,
                task.relevant,
                state_count,
                edge_count,
                percentile(&mut compile_times, 50),
                percentile(&mut compile_times, 95),
            );
        }
        println!(
            "summary mode={} relevant_recall={}/2 reverse_order_match={} short_total_match={}",
            mode.name,
            recalled,
            search_contains(&engine, "toukyoutochou", "reversed")?,
            search_contains(&engine, "tochou", "short")?,
        );
        engine.shutdown()?;
    }

    let dense_segmentation = DictionarySegmentation::LATTICE.min_reading_chars(1);
    let dense_compiler = QueryCompiler::new(
        RustMigemo::from_bytes(bytes.clone())?
            .with_reading_variants(ReadingVariants::NONE)
            .with_dictionary_segmentation(dense_segmentation),
    );
    let mut dense_times = Vec::with_capacity(samples);
    let mut dense_states = 0usize;
    let mut dense_edges = 0usize;
    for _ in 0..samples {
        let started = Instant::now();
        let program = dense_compiler.compile("aaaaaaaa")?;
        dense_times.push(started.elapsed().as_nanos());
        dense_states = program.state_count();
        dense_edges = program.edge_count();
        black_box(program);
    }
    let mut direct_outputs = 0usize;
    let direct_error = RustMigemo::from_bytes(bytes)?
        .with_reading_variants(ReadingVariants::NONE)
        .with_dictionary_segmentation(dense_segmentation)
        .expand("aaaaaaaa", &mut |_| {
            direct_outputs += 1;
            true
        })
        .is_err();
    println!(
        "dense complete_products={} shared_states={} shared_edges={} direct_outputs_before_limit={} direct_limit_error={} compile_ns_p50={} compile_ns_p95={}",
        complete_products(0, 0),
        dense_states,
        dense_edges,
        direct_outputs,
        direct_error,
        percentile(&mut dense_times, 50),
        percentile(&mut dense_times, 95),
    );
    Ok(())
}

fn fixture_engine(
    bytes: Vec<u8>,
    segmentation: DictionarySegmentation,
) -> Result<Engine, Box<dyn std::error::Error>> {
    let expander = RustMigemo::from_bytes(bytes)?
        .with_reading_variants(ReadingVariants::NONE)
        .with_dictionary_segmentation(segmentation);
    let engine = Engine::new(EngineConfig::default(), expander)?;
    let source = engine.create_source("fixture")?;
    source.apply_batch(
        Batch::new()
            .upsert(Item::new("digestive").field("stem", "消化器内科"))
            .upsert(Item::new("metropolitan").field("stem", "東京都庁"))
            .upsert(Item::new("reversed").field("stem", "庁都東京"))
            .upsert(Item::new("short").field("stem", "都庁")),
    )?;
    source.set_state(SourceState::Ready)?;
    Ok(engine)
}

fn search_contains(
    engine: &Engine,
    query: &str,
    target: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let revision = engine.set_query(query)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
            return Ok(snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key_utf8().is_some_and(|key| key == target)));
        }
        if Instant::now() >= deadline {
            return Err(format!("search timed out for {query:?}").into());
        }
        std::thread::yield_now();
    }
}

fn fixture_dictionary() -> Vec<u8> {
    let mut dictionary = HashMap::from([
        ("しょうかき".to_owned(), vec!["消化器".to_owned()]),
        ("ないか".to_owned(), vec!["内科".to_owned()]),
        ("とうきょう".to_owned(), vec!["東京".to_owned()]),
        ("と".to_owned(), vec!["都".to_owned()]),
        ("ちょう".to_owned(), vec!["庁".to_owned()]),
    ]);
    const VALUES: &[&str] = &["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛"];
    for length in 1..=4 {
        dictionary.insert(
            "あ".repeat(length),
            VALUES.iter().map(|value| (*value).to_owned()).collect(),
        );
    }
    compact_dictionary_builder::build(dictionary)
}

fn complete_products(position: usize, parts: usize) -> usize {
    if position == 8 {
        return usize::from((2..=4).contains(&parts));
    }
    if parts == 4 {
        return 0;
    }
    (1..=4)
        .filter(|length| position + length <= 8)
        .map(|length| 8 * complete_products(position + length, parts + 1))
        .sum()
}

fn percentile(samples: &mut [u128], percentile: usize) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * percentile).div_ceil(100).saturating_sub(1)]
}
