//! Fixed-snapshot quality probe with the sample CLI's actual Lindera provider.
//! Set KASANE_BENCH_DICTIONARY_PATH to a compact Migemo dictionary. This is a
//! labelled synthetic corpus, not an estimate of population search quality.
//!
//! A uses input-side dictionary expansion. B retains the same Migemo IME
//! conversion but filters dictionary surface expansions and registers candidate
//! kana/romaji readings. C uses both. D uses the standalone, dictionary-free
//! IME route and candidate readings. The scorer and original fields are shared.

#[path = "../src/reading.rs"]
#[allow(dead_code)]
mod reading;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateEvaluation, CandidateText, Coverage, DictionarySegmentation, Engine,
    EngineConfig, Expansion, ExpansionError, FieldId, InterpretationKind, Item, ItemId,
    JapaneseExpander, RepresentationInput, RepresentationKind, RepresentationProvider,
    RepresentationState, RomanKanaExpander, RustMigemo, SearchProfile, Snapshot, SourceState,
    TypoConfig, TypoExpanding,
};
use serde_json::{Value, json};

const TOP_K: usize = 20;
const SCHEMA: &str = "kasane.provider-quality.v2";

#[derive(Clone, Copy)]
struct Case {
    key: &'static str,
    stem: &'static str,
    group: &'static str,
    gold_readings: &'static [&'static str],
    path: &'static str,
}

const CASES: &[Case] = &[
    Case {
        key: "kana-name",
        stem: "たみっち",
        group: "kana",
        gold_readings: &["たみっち"],
        path: "fixture/たみっち.jpg",
    },
    Case {
        key: "konkai",
        stem: "今回",
        group: "common",
        gold_readings: &["こんかい"],
        path: "fixture/今回.txt",
    },
    Case {
        key: "digestive",
        stem: "消化器内科",
        group: "medical",
        gold_readings: &["しょうかきないか"],
        path: "fixture/消化器内科.txt",
    },
    Case {
        key: "homophone",
        stem: "消火器内科",
        group: "medical",
        gold_readings: &["しょうかきないか"],
        path: "fixture/消火器内科.txt",
    },
    Case {
        key: "heart",
        stem: "心不全",
        group: "medical",
        gold_readings: &["しんふぜん"],
        path: "fixture/心不全.txt",
    },
    Case {
        key: "metro",
        stem: "東京都庁",
        group: "place",
        gold_readings: &["とうきょうとちょう"],
        path: "fixture/東京都庁.txt",
    },
    Case {
        key: "sakuramachi",
        stem: "桜町",
        group: "place",
        gold_readings: &["さくらまち"],
        path: "fixture/桜町.txt",
    },
    Case {
        key: "ordinary-person",
        stem: "山田太郎",
        group: "person",
        gold_readings: &["やまだたろう"],
        path: "fixture/山田太郎.txt",
    },
    Case {
        key: "opaque-person",
        stem: "小鳥遊",
        group: "person",
        gold_readings: &["たかなし"],
        path: "fixture/小鳥遊.txt",
    },
    Case {
        key: "today",
        stem: "今日",
        group: "multiple-reading",
        gold_readings: &["きょう", "こんにち"],
        path: "fixture/今日.txt",
    },
    Case {
        key: "mixed",
        stem: "東京CT",
        group: "mixed",
        gold_readings: &["とうきょうCT"],
        path: "fixture/東京CT.txt",
    },
    Case {
        key: "unknown-han",
        stem: "𪚥𪚥",
        group: "unknown",
        gold_readings: &[],
        path: "fixture/𪚥𪚥.txt",
    },
    Case {
        key: "known-around-unknown",
        stem: "今回𪚥内科",
        group: "mixed-unknown",
        gold_readings: &[],
        path: "fixture/今回𪚥内科.txt",
    },
    Case {
        key: "different-unknown",
        stem: "今回𪚢内科",
        group: "mixed-unknown-decoy",
        gold_readings: &[],
        path: "fixture/今回𪚢内科.txt",
    },
    Case {
        key: "long-gap",
        stem: "memo",
        group: "decoy",
        gold_readings: &[],
        path: "fixture/t-a-m-i-t-t-i/memo.txt",
    },
    Case {
        key: "reversed",
        stem: "内科消化器",
        group: "decoy",
        gold_readings: &[],
        path: "fixture/内科消化器.txt",
    },
    Case {
        key: "literal-gakou",
        stem: "gakou",
        group: "literal-control",
        gold_readings: &[],
        path: "fixture/gakou.txt",
    },
    Case {
        key: "plain-gakou",
        stem: "がこう",
        group: "mora-control",
        gold_readings: &["がこう"],
        path: "fixture/がこう.txt",
    },
    Case {
        key: "school",
        stem: "学校",
        group: "mora-sokuon",
        gold_readings: &["がっこう"],
        path: "fixture/学校.txt",
    },
    Case {
        key: "literal-shiyou",
        stem: "shiyou",
        group: "literal-control",
        gold_readings: &[],
        path: "fixture/shiyou.txt",
    },
    Case {
        key: "plain-shiyou",
        stem: "しよう",
        group: "mora-control",
        gold_readings: &["しよう"],
        path: "fixture/しよう.txt",
    },
    Case {
        key: "prize",
        stem: "賞",
        group: "mora-small-kana",
        gold_readings: &["しょう"],
        path: "fixture/賞.txt",
    },
];

#[derive(Clone, Copy)]
struct Task {
    query: &'static str,
    target: &'static str,
    group: &'static str,
}

const TASKS: &[Task] = &[
    Task {
        query: "tamitti",
        target: "kana-name",
        group: "kana",
    },
    Task {
        query: "konkai",
        target: "konkai",
        group: "common",
    },
    Task {
        query: "syokakinaika",
        target: "digestive",
        group: "medical",
    },
    Task {
        query: "shkakinaika",
        target: "digestive",
        group: "medical",
    },
    Task {
        query: "shinfuzen",
        target: "heart",
        group: "medical",
    },
    Task {
        query: "toukyoutochou",
        target: "metro",
        group: "place",
    },
    Task {
        query: "sakuramachi",
        target: "sakuramachi",
        group: "place",
    },
    Task {
        query: "yamadatarou",
        target: "ordinary-person",
        group: "person",
    },
    Task {
        query: "takanashi",
        target: "opaque-person",
        group: "person",
    },
    Task {
        query: "kyou",
        target: "today",
        group: "multiple-reading",
    },
    Task {
        query: "konnichi",
        target: "today",
        group: "multiple-reading",
    },
    Task {
        query: "toukyouCT",
        target: "mixed",
        group: "mixed",
    },
    Task {
        query: "konkai𪚥naika",
        target: "known-around-unknown",
        group: "mixed-unknown",
    },
    Task {
        query: "消化器naika",
        target: "digestive",
        group: "mixed-source-reading",
    },
    Task {
        query: "しょうかき内科",
        target: "digestive",
        group: "mixed-source-reading",
    },
    Task {
        query: "消化器nka",
        target: "digestive",
        group: "mixed-source-keys",
    },
    Task {
        query: "gakou",
        target: "literal-gakou",
        group: "literal-control",
    },
    Task {
        query: "gakou",
        target: "plain-gakou",
        group: "mora-control",
    },
    Task {
        query: "gakou",
        target: "school",
        group: "mora-sokuon",
    },
    Task {
        query: "shiyou",
        target: "literal-shiyou",
        group: "literal-control",
    },
    Task {
        query: "shiyou",
        target: "plain-shiyou",
        group: "mora-control",
    },
    Task {
        query: "shiyou",
        target: "prize",
        group: "mora-small-kana",
    },
];

struct AnalyzedCase {
    case: &'static Case,
    representations: Vec<RepresentationInput>,
    full_readings: Vec<String>,
    full_romaji: Vec<String>,
    analysis_us: u128,
}

#[derive(Debug)]
struct KanaOnly(RustMigemo);

impl JapaneseExpander for KanaOnly {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        self.0.expand(term, &mut |expansion| {
            if expansion.kind() == InterpretationKind::Kana {
                emit(expansion)
            } else {
                true
            }
        })
    }

    fn generation(&self) -> u64 {
        self.0.generation()
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        self.0.retained_payload_bytes()
    }
}

#[derive(Default)]
struct GroupTotals {
    tasks: usize,
    reached: usize,
    recalled: usize,
    priority_hits: usize,
    query_errors: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dictionary_path = std::env::var_os("KASANE_BENCH_DICTIONARY_PATH")
        .ok_or("set KASANE_BENCH_DICTIONARY_PATH to a compact Migemo dictionary")?;
    let dictionary_bytes = fs::read(&dictionary_path)?;
    let provider = reading::JapaneseReadingProvider::new().map_err(io::Error::other)?;
    let stem_field = FieldId::new("stem");
    let analyzed = CASES
        .iter()
        .map(|case| {
            let started = Instant::now();
            let representations =
                provider.representations(CandidateText::new(&stem_field, 0, case.stem))?;
            let analysis_us = started.elapsed().as_micros();
            let full_readings = representations
                .iter()
                .filter(|representation| {
                    full_stem_representation(
                        representation,
                        case.stem,
                        RepresentationKind::ReadingKana,
                    )
                })
                .map(|representation| representation.text().to_owned())
                .collect::<Vec<_>>();
            let full_romaji = representations
                .iter()
                .filter(|representation| {
                    full_stem_representation(
                        representation,
                        case.stem,
                        RepresentationKind::ReadingRomaji,
                    )
                })
                .map(|representation| representation.text().to_owned())
                .collect::<Vec<_>>();
            Ok::<_, kasane_engine::RepresentationError>(AnalyzedCase {
                case,
                representations,
                full_readings,
                full_romaji,
                analysis_us,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    emit(json!({
        "schema": SCHEMA,
        "type": "config",
        "dictionary_bytes": dictionary_bytes.len(),
        "provider": provider.identity().name(),
        "provider_version": provider.identity().version(),
        "candidate_count": CASES.len(),
        "task_count": TASKS.len(),
        "top_k": TOP_K,
        "snapshot": "fixed; all originals and provider readings registered before search",
        "candidate_recall_at_fixed_m": null,
        "standalone_route": "D-standalone uses no compact dictionary expansion",
    }))?;
    for analyzed_case in &analyzed {
        let eligible = reading::contains_han(analyzed_case.case.stem);
        let covered = analyzed_case
            .case
            .gold_readings
            .iter()
            .filter(|gold| {
                analyzed_case
                    .full_readings
                    .iter()
                    .any(|actual| actual == *gold)
            })
            .count();
        emit(json!({
            "schema": SCHEMA,
            "type": "provider",
            "candidate": analyzed_case.case.key,
            "group": analyzed_case.case.group,
            "stem": analyzed_case.case.stem,
            "eligible": eligible,
            "gold_readings": analyzed_case.case.gold_readings,
            "full_readings": analyzed_case.full_readings,
            "full_romaji": analyzed_case.full_romaji,
            "analysis_us": analyzed_case.analysis_us,
            "representation_count": analyzed_case.representations.len(),
            "representation_text_bytes": analyzed_case.representations.iter().map(|representation| representation.text().len()).sum::<usize>(),
            "representation_origin_spans": analyzed_case.representations.iter().map(|representation| representation.origins().len()).sum::<usize>(),
            "gold_readings_covered": if eligible { Some(covered) } else { None },
            "partial_representations": analyzed_case.representations.len().saturating_sub(analyzed_case.full_readings.len() + analyzed_case.full_romaji.len()),
        }))?;
    }

    for route in [
        "A-input",
        "B-candidate-readings",
        "C-hybrid",
        "D-standalone",
    ] {
        let engine = match route {
            "D-standalone" => Engine::new_indexed(cli_config(), RomanKanaExpander::standard())?,
            _ => {
                let dictionary = RustMigemo::from_bytes(dictionary_bytes.clone())?
                    .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
                match route {
                    "B-candidate-readings" => {
                        Engine::new_indexed(cli_config(), TypoExpanding::new(KanaOnly(dictionary)))?
                    }
                    _ => Engine::new_indexed(cli_config(), TypoExpanding::new(dictionary))?,
                }
            }
        };
        run_route(&engine, route, &provider, &analyzed)?;
        engine.shutdown()?;
    }
    Ok(())
}

fn full_stem_representation(
    representation: &RepresentationInput,
    stem: &str,
    kind: RepresentationKind,
) -> bool {
    if representation.kind() != kind {
        return false;
    }
    let origins = representation.origins();
    origins.first().is_some_and(|first| {
        first.source_byte_range().start == 0 && first.representation_byte_range().start == 0
    }) && origins.last().is_some_and(|last| {
        last.source_byte_range().end == stem.len()
            && last.representation_byte_range().end == representation.text().len()
    }) && origins.windows(2).all(|pair| {
        pair[0].source_byte_range().end == pair[1].source_byte_range().start
            && pair[0].representation_byte_range().end == pair[1].representation_byte_range().start
    })
}

fn cli_config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .field_cost("name", 2)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(50).expect("nonzero result limit"),
        ..EngineConfig::default()
    }
}

fn run_route(
    engine: &Engine,
    route: &str,
    provider: &reading::JapaneseReadingProvider,
    analyzed: &[AnalyzedCase],
) -> Result<(), Box<dyn std::error::Error>> {
    let source = engine.create_source("provider-quality")?;
    let with_readings = route != "A-input";
    if with_readings {
        source.set_representation_provider(
            provider.identity(),
            RepresentationState::Ready {
                generation: provider.identity().generation(),
            },
        )?;
    }
    let batch = analyzed.iter().fold(Batch::new(), |batch, candidate| {
        let name = candidate
            .case
            .path
            .rsplit('/')
            .next()
            .expect("fixture filename");
        let mut item = Item::new(candidate.case.key)
            .field("stem", candidate.case.stem)
            .field("name", name)
            .field("path", candidate.case.path);
        if with_readings {
            for representation in &candidate.representations {
                item = item.representation(representation.clone());
            }
        }
        batch.upsert(item)
    });
    source.apply_batch(batch)?;
    let ready_revision = source.set_state(SourceState::Ready)?;
    let mut totals = BTreeMap::<&str, GroupTotals>::new();

    for task in TASKS {
        let target = analyzed
            .iter()
            .find(|candidate| candidate.case.key == task.target)
            .expect("labelled target");
        let target_id = ItemId::new(source.id().clone(), task.target);
        engine.watch_candidate_timing(Some(&target_id))?;
        let revision = match engine.set_query(task.query) {
            Ok(revision) => revision,
            Err(error) => {
                let group = totals.entry(task.group).or_default();
                group.tasks += 1;
                group.query_errors += 1;
                emit(json!({
                    "schema": SCHEMA,
                    "type": "task",
                    "route": route,
                    "query": task.query,
                    "target": task.target,
                    "group": task.group,
                    "status": "query_error",
                    "error": error.to_string(),
                    "matcher_reached": false,
                    "rank": null,
                    "recall_at_20": false,
                    "priority_at_query_start": null,
                }))?;
                continue;
            }
        };
        let snapshot = wait_complete(engine, revision, ready_revision)?;
        if snapshot.known_items() != CASES.len()
            || snapshot.evaluated_items() != CASES.len()
            || !snapshot.limitations().is_empty()
        {
            return Err(format!("{route} {} did not complete the fixed model", task.query).into());
        }
        let diagnostic = engine.diagnose_candidate(&target_id, revision)?;
        if !diagnostic.snapshot_current || diagnostic.snapshot_coverage != Coverage::Complete {
            return Err(format!("{route} {} diagnostic is not current", task.query).into());
        }
        let (reached, rank) = match diagnostic.evaluation {
            CandidateEvaluation::Matched { rank, .. } => (true, rank),
            CandidateEvaluation::Unmatched => (false, None),
            ref other => {
                return Err(
                    format!("{route} {} unexpected target state {other:?}", task.query).into(),
                );
            }
        };
        let recalled = rank.is_some_and(|position| position < TOP_K);
        let group = totals.entry(task.group).or_default();
        group.tasks += 1;
        group.reached += usize::from(reached);
        group.recalled += usize::from(recalled);
        group.priority_hits += usize::from(diagnostic.priority_at_query_start == Some(true));
        let covered_gold = target
            .case
            .gold_readings
            .iter()
            .any(|gold| target.full_readings.iter().any(|actual| actual == *gold));
        let timing = diagnostic.timing;
        emit(json!({
            "schema": SCHEMA,
            "type": "task",
            "route": route,
            "query": task.query,
            "target": task.target,
            "group": task.group,
            "provider_gold_full_reading": covered_gold,
            "matcher_reached": reached,
            "status": "complete",
            "rank": rank,
            "recall_at_20": recalled,
            "priority_at_query_start": diagnostic.priority_at_query_start,
            "priority_items": snapshot.diagnostics().priority_items,
            "query_interpretations": diagnostic.query_interpretations.iter().map(|term| term.iter().map(|kind| format!("{kind:?}")).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "candidate_representations": diagnostic.representation_kinds.iter().map(|kind| format!("{kind:?}")).collect::<Vec<_>>(),
            "term_outcomes": diagnostic.term_evaluations.iter().map(|term| format!("{:?}", term.outcome)).collect::<Vec<_>>(),
            "first_result_snapshot_us": timing.and_then(|value| value.first_snapshot).map(|duration| duration.as_micros()),
            "evaluation_received_us": timing.and_then(|value| value.evaluation_received).map(|duration| duration.as_micros()),
            "query_complete_us": snapshot.diagnostics().query_elapsed.as_micros(),
        }))?;
    }
    for (group, total) in totals {
        emit(json!({
            "schema": SCHEMA,
            "type": "summary",
            "route": route,
            "group": group,
            "tasks": total.tasks,
            "matcher_reached": total.reached,
            "recall_at_20": total.recalled,
            "priority_hits": total.priority_hits,
            "query_errors": total.query_errors,
            "candidate_recall_at_fixed_m": null,
        }))?;
    }
    Ok(())
}

fn wait_complete(
    engine: &Engine,
    revision: kasane_engine::QueryRevision,
    store_revision: kasane_engine::StoreRevision,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = engine.latest_snapshot()?;
        if snapshot.query_revision() == revision
            && snapshot.store_revision() >= store_revision
            && snapshot.coverage() == Coverage::Complete
        {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(format!("fixed quality probe timed out: {snapshot:?}").into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn emit(record: Value) -> io::Result<()> {
    writeln!(io::stdout().lock(), "{record}")
}
