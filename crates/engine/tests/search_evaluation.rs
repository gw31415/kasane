#![cfg(feature = "migemo")]

//! A small, labelled search fixture. These numbers describe only this fixture.
//! The priority index schedules hints first, then all remaining candidates;
//! the on-demand diagnostic distinguishes registered/unmatched/ranked/displayed.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateCounterfactual, CandidateDiagnostic, CandidateEvaluation,
    CandidateProbeOutcome, CandidateSurface, CandidateTermOutcome, Confidence, Coverage,
    DictionarySegmentation, Engine, EngineConfig, EngineError, FieldId, InterpretationKind, Item,
    ItemId, JapaneseExpander, LiteralOnly, OriginSpan, ProviderIdentity, RepresentationInput,
    RepresentationKind, RepresentationState, RustMigemo, SearchProfile, Snapshot, SourceId,
    SourceState, TypoConfig, TypoExpanding,
};
use rustmigemo::migemo::compact_dictionary_builder;

const TOP_K: usize = 3;
const FULL_LIMIT: usize = 16;
const CORPUS_ITEMS: usize = 14;

#[derive(Debug, Clone, Copy)]
struct Task {
    query: &'static str,
    relevant: &'static [&'static str],
}

const SEARCH_TASKS: &[Task] = &[
    Task {
        query: "tamitti",
        relevant: &["roman-exact", "kana-name"],
    },
    Task {
        query: "syokakinaika",
        relevant: &["digestive", "compound-with-separator"],
    },
    Task {
        query: "shkakinaika",
        relevant: &["digestive", "compound-with-separator"],
    },
    Task {
        query: "sakuramachi",
        relevant: &["unknown-name"],
    },
];

const PROTECTED_TASKS: &[Task] = &[
    Task {
        query: "2mg",
        relevant: &["dose-2"],
    },
    Task {
        query: "v1.2",
        relevant: &["version-12"],
    },
    Task {
        query: "C++",
        relevant: &["language-cpp"],
    },
];

#[derive(Debug)]
struct TaskOutcome {
    task: Task,
    ranking: Vec<String>,
    diagnostics: Vec<(String, CandidateDiagnostic)>,
    reachable: usize,
    recall_at_k: f64,
    reciprocal_rank: f64,
}

impl TaskOutcome {
    fn from_snapshot(task: Task, snapshot: &Snapshot, engine: &Engine, source: &SourceId) -> Self {
        let ranking = snapshot
            .results()
            .iter()
            .map(|result| {
                result
                    .item_id()
                    .key_utf8()
                    .expect("UTF-8 fixture ID")
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let reachable = task
            .relevant
            .iter()
            .filter(|key| ranking.iter().any(|candidate| candidate == *key))
            .count();
        let recalled = task
            .relevant
            .iter()
            .filter(|key| {
                ranking
                    .iter()
                    .take(TOP_K)
                    .any(|candidate| candidate == *key)
            })
            .count();
        let reciprocal_rank = ranking
            .iter()
            .take(TOP_K)
            .position(|candidate| task.relevant.contains(&candidate.as_str()))
            .map_or(0.0, |index| 1.0 / (index + 1) as f64);
        let diagnostics = task
            .relevant
            .iter()
            .map(|key| {
                let id = ItemId::new(source.clone(), *key);
                let diagnostic = engine
                    .diagnose_candidate(&id, snapshot.query_revision())
                    .expect("labelled candidate diagnostic");
                assert!(diagnostic.snapshot_current);
                assert_eq!(diagnostic.snapshot_coverage, Coverage::Complete);
                assert!(diagnostic.limitations.is_empty());
                assert!(
                    diagnostic.item_revision.is_some(),
                    "labelled item registered"
                );
                assert_eq!(diagnostic.source_state, Some(SourceState::Ready));
                match diagnostic.evaluation {
                    CandidateEvaluation::Matched {
                        rank: Some(rank), ..
                    } => {
                        assert_eq!(
                            Some(rank),
                            ranking.iter().position(|candidate| candidate == key)
                        );
                        assert_eq!(diagnostic.displayed_rank, Some(rank));
                    }
                    CandidateEvaluation::Unmatched => {
                        assert!(!ranking.iter().any(|candidate| candidate == key));
                        assert_eq!(diagnostic.displayed_rank, None);
                    }
                    ref other => {
                        panic!("complete fixture has unexpected candidate state {other:?}")
                    }
                }
                ((*key).to_owned(), diagnostic)
            })
            .collect();
        Self {
            task,
            ranking,
            diagnostics,
            reachable,
            recall_at_k: recalled as f64 / task.relevant.len() as f64,
            reciprocal_rank,
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.ranking.iter().any(|candidate| candidate == key)
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.ranking.iter().position(|candidate| candidate == key)
    }

    fn diagnostic(&self, key: &str) -> &CandidateDiagnostic {
        &self
            .diagnostics
            .iter()
            .find(|(candidate, _)| candidate == key)
            .expect("named relevant candidate")
            .1
    }
}

#[derive(Debug)]
struct RouteOutcome {
    label: &'static str,
    tasks: Vec<TaskOutcome>,
    protected: Vec<TaskOutcome>,
}

impl RouteOutcome {
    fn task(&self, query: &str) -> &TaskOutcome {
        self.tasks
            .iter()
            .find(|outcome| outcome.task.query == query)
            .expect("named fixture task")
    }

    fn totals(&self) -> (usize, usize, f64, f64) {
        let relevant = self.tasks.iter().map(|task| task.task.relevant.len()).sum();
        let reachable = self.tasks.iter().map(|task| task.reachable).sum();
        let recall_at_k =
            self.tasks.iter().map(|task| task.recall_at_k).sum::<f64>() / self.tasks.len() as f64;
        let mrr = self
            .tasks
            .iter()
            .map(|task| task.reciprocal_rank)
            .sum::<f64>()
            / self.tasks.len() as f64;
        (relevant, reachable, recall_at_k, mrr)
    }
}

#[test]
fn fixed_corpus_records_input_candidate_and_hybrid_reachability() {
    let dictionary = fixture_dictionary();
    let query_side = || {
        TypoExpanding::new(
            RustMigemo::from_bytes(dictionary.clone())
                .expect("small controlled dictionary")
                .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
        )
    };
    let a = evaluate_route("A-input", query_side(), false);
    let b = evaluate_route("B-candidate", LiteralOnly, true);
    let c = evaluate_route("C-hybrid", query_side(), true);

    for route in [&a, &b, &c] {
        let tamitti = route.task("tamitti");
        assert!(
            tamitti.contains("kana-name"),
            "{}: {tamitti:?}",
            route.label
        );
        assert!(
            tamitti.position("kana-name") < tamitti.position("long-gap"),
            "{}: dense Japanese file name must outrank a path subsequence: {tamitti:?}",
            route.label
        );
        assert!(
            route.task("syokakinaika").contains("digestive"),
            "{} must reach the whole compound",
            route.label
        );
        assert!(
            route.task("syokakinaika").contains("fire-extinguisher"),
            "{} must leave same-reading candidates possible",
            route.label
        );
        for protected in &route.protected {
            assert_eq!(protected.reachable, 1, "{}: {protected:?}", route.label);
        }
        assert!(
            !route.protected[0].contains("dose-20"),
            "{} must protect 2mg from 20mg",
            route.label
        );
        assert!(
            !route.protected[1].contains("version-13"),
            "{} must protect v1.2 from v1.3",
            route.label
        );
        assert!(
            !route.protected[2].contains("language-c"),
            "{} must protect C++ from C",
            route.label
        );
    }

    assert!(a.task("syokakinaika").contains("compound-with-separator"));
    assert!(!b.task("syokakinaika").contains("compound-with-separator"));
    assert!(c.task("syokakinaika").contains("compound-with-separator"));
    assert!(a.task("shkakinaika").contains("digestive"));
    assert!(a.task("shkakinaika").contains("compound-with-separator"));
    assert!(c.task("shkakinaika").contains("compound-with-separator"));
    assert!(!a.task("sakuramachi").contains("unknown-name"));
    assert!(b.task("sakuramachi").contains("unknown-name"));
    assert!(c.task("sakuramachi").contains("unknown-name"));
    assert!(b.task("shkakinaika").contains("digestive"));
    assert!(c.task("shkakinaika").contains("digestive"));
    assert_eq!(
        a.task("sakuramachi")
            .diagnostic("unknown-name")
            .representation_kinds,
        Vec::<RepresentationKind>::new(),
    );
    assert_eq!(
        a.task("sakuramachi").diagnostic("unknown-name").evaluation,
        CandidateEvaluation::Unmatched,
    );
    assert_eq!(
        a.task("sakuramachi")
            .diagnostic("unknown-name")
            .term_evaluations[0]
            .outcome,
        CandidateTermOutcome::Unmatched,
    );
    assert!(
        a.task("sakuramachi")
            .diagnostic("unknown-name")
            .query_interpretations[0]
            .contains(&InterpretationKind::Literal)
    );
    assert!(
        a.task("sakuramachi")
            .diagnostic("unknown-name")
            .query_interpretations[0]
            .contains(&InterpretationKind::Kana)
    );
    assert!(
        !a.task("sakuramachi")
            .diagnostic("unknown-name")
            .query_interpretations[0]
            .contains(&InterpretationKind::DictionaryExact)
    );
    assert!(
        b.task("sakuramachi")
            .diagnostic("unknown-name")
            .representation_kinds
            .contains(&RepresentationKind::ReadingRomaji)
    );
    assert_eq!(
        b.task("sakuramachi")
            .diagnostic("unknown-name")
            .query_interpretations,
        vec![vec![InterpretationKind::Literal]],
    );
    assert!(matches!(
        b.task("sakuramachi")
            .diagnostic("unknown-name")
            .term_evaluations[0]
            .outcome,
        CandidateTermOutcome::Matched {
            surface: CandidateSurface::Representation(RepresentationKind::ReadingRomaji),
            interpretation: Some(InterpretationKind::Literal),
            typing_correction: false,
            ..
        }
    ));
    assert_eq!(
        b.task("syokakinaika")
            .diagnostic("compound-with-separator")
            .evaluation,
        CandidateEvaluation::Unmatched,
    );
    assert_eq!(c.totals().1, c.totals().0, "hybrid fixture reachability");
    assert_eq!(c.totals().2, 1.0, "hybrid fixture Recall@3");

    for route in [&a, &b, &c] {
        let (relevant, reachable, recall, mrr) = route.totals();
        eprintln!(
            "{} fixture: reachable={reachable}/{relevant}, mean Recall@{TOP_K}={recall:.3}, MRR@{TOP_K}={mrr:.3}",
            route.label
        );
        for task in &route.tasks {
            eprintln!(
                "  {:?}: reachable={}/{}, Recall@{}={:.3}, RR@{}={:.3}, ranking={:?}",
                task.task.query,
                task.reachable,
                task.task.relevant.len(),
                TOP_K,
                task.recall_at_k,
                TOP_K,
                task.reciprocal_rank,
                task.ranking
            );
            for (key, diagnostic) in &task.diagnostics {
                eprintln!(
                    "    {key}: query={:?}, representations={:?}, evaluation={:?}, displayed_rank={:?}",
                    diagnostic.query_interpretations,
                    diagnostic.representation_kinds,
                    diagnostic.evaluation,
                    diagnostic.displayed_rank
                );
            }
        }
    }
}

#[test]
fn migemo_input_route_can_be_probed_with_a_missing_candidate_reading() {
    let expander = TypoExpanding::new(
        RustMigemo::from_bytes(fixture_dictionary())
            .expect("small controlled dictionary")
            .with_dictionary_segmentation(DictionarySegmentation::TWO_PART),
    );
    let engine = Engine::new(test_config(), expander).expect("input-side route");
    let source = engine.create_source("counterfactual").expect("source");
    source
        .upsert(file_item("unknown-name", "桜町.txt"))
        .expect("candidate without a reading");
    source.set_state(SourceState::Ready).expect("ready");
    let query_revision = engine.set_query("sakuramachi").expect("query");
    let snapshot = wait_for(&engine, |snapshot| {
        snapshot.query_revision() == query_revision && snapshot.coverage() == Coverage::Complete
    });
    assert!(snapshot.results().is_empty());
    let id = ItemId::new(source.id().clone(), "unknown-name");
    let provider = fixture_provider();
    let probe = engine
        .diagnose_candidate_counterfactual(
            &id,
            query_revision,
            CandidateCounterfactual::new().representation(reading(
                "桜町",
                "sakuramachi",
                &provider,
            )),
        )
        .expect("hypothetical reading");
    assert_eq!(probe.baseline, CandidateProbeOutcome::Unmatched);
    assert!(matches!(
        probe.candidate_only,
        Some(CandidateProbeOutcome::Matched(_))
    ));
    assert!(probe.query_only.is_none());
    assert!(probe.joint.is_none());
    assert_eq!(
        engine
            .diagnose_candidate(&id, query_revision)
            .expect("actual candidate")
            .evaluation,
        CandidateEvaluation::Unmatched
    );
    engine.shutdown().expect("shutdown");
}

#[test]
fn time_ordered_arrival_separates_original_discovery_from_reading_match() {
    let engine = Engine::new(test_config(), LiteralOnly).expect("engine");
    let source = engine.create_source("events").expect("source");
    let provider = fixture_provider();
    source
        .set_representation_provider(
            &provider,
            RepresentationState::Building {
                generation: 1,
                completed: 0,
                pending: 1,
            },
        )
        .expect("provider state");
    let original = file_item("late", "消化器内科.txt");
    let (ack, revision) = source
        .upsert_with_item_revision(original)
        .expect("original registration");
    source
        .set_state(SourceState::Ready)
        .expect("discovery done");
    let query_revision = engine
        .set_query("shoukakinaika")
        .expect("search before reading arrives");
    let discovered = wait_for(&engine, |snapshot| {
        snapshot.query_revision() == query_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot.store_revision() >= ack.store_revision
    });
    assert_eq!(discovered.known_items(), 1);
    assert_eq!(discovered.evaluated_items(), 1);
    assert!(discovered.results().is_empty());
    let id = ItemId::new(source.id().clone(), "late");
    let before_diagnostic = engine
        .diagnose_candidate(&id, query_revision)
        .expect("before-reading candidate diagnosis");
    assert_eq!(before_diagnostic.evaluation, CandidateEvaluation::Unmatched);
    assert!(before_diagnostic.representation_kinds.is_empty());
    assert!(before_diagnostic.snapshot_current);
    assert_eq!(before_diagnostic.displayed_rank, None);
    assert!(matches!(
        discovered.representation_states()[0].1,
        RepresentationState::Building { pending: 1, .. }
    ));

    let epoch = source.producer().epoch();
    assert!(
        source
            .upsert_representations_if_current(
                &id,
                revision,
                epoch,
                &provider,
                vec![reading("消化器内科", "shoukakinaika", &provider)],
            )
            .expect("reading arrives")
    );
    source
        .set_representation_state(RepresentationState::Ready { generation: 1 })
        .expect("reading work done");
    let enriched = wait_for(&engine, |snapshot| {
        snapshot.query_revision() == query_revision
            && snapshot.coverage() == Coverage::Complete
            && snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key_utf8() == Some("late"))
            && matches!(
                snapshot.representation_states()[0].1,
                RepresentationState::Ready { generation: 1 }
            )
    });
    assert_eq!(enriched.known_items(), 1);
    assert_eq!(enriched.evaluated_items(), 1);
    assert!(enriched.store_revision() > discovered.store_revision());
    let after_diagnostic = engine
        .diagnose_candidate(&id, query_revision)
        .expect("after-reading candidate diagnosis");
    assert!(
        after_diagnostic
            .representation_kinds
            .contains(&RepresentationKind::ReadingRomaji)
    );
    assert!(matches!(
        after_diagnostic.evaluation,
        CandidateEvaluation::Matched { rank: Some(0), .. }
    ));
    assert_eq!(after_diagnostic.displayed_rank, Some(0));

    source.remove("late").expect("delete candidate");
    let next_query = engine
        .set_query("late")
        .expect("query change after deletion");
    let deleted = wait_for(&engine, |snapshot| {
        snapshot.query_revision() == next_query && snapshot.coverage() == Coverage::Complete
    });
    assert_eq!(deleted.known_items(), 0);
    assert!(deleted.results().is_empty());
    let deleted_diagnostic = engine
        .diagnose_candidate(&id, next_query)
        .expect("deleted candidate diagnosis");
    assert_eq!(
        deleted_diagnostic.evaluation,
        CandidateEvaluation::NotRegistered
    );
    assert!(matches!(
        engine.diagnose_candidate(&id, query_revision),
        Err(EngineError::StaleQueryRevision { .. })
    ));
    assert!(
        !source
            .upsert_representations_if_current(
                &id,
                revision,
                epoch,
                &provider,
                vec![reading("消化器内科", "shoukakinaika", &provider)],
            )
            .expect("stale reading cannot resurrect deleted item")
    );
    engine.shutdown().expect("shutdown");
}

fn evaluate_route<E: JapaneseExpander>(
    label: &'static str,
    expander: E,
    with_readings: bool,
) -> RouteOutcome {
    let engine = Engine::new(test_config(), expander).expect("engine");
    let source = engine.create_source("fixture").expect("source");
    let batch = fixture_items(with_readings)
        .into_iter()
        .fold(Batch::new(), |batch, item| batch.upsert(item));
    source.apply_batch(batch).expect("fixed corpus");
    source
        .set_state(SourceState::Ready)
        .expect("fixed corpus ready");

    let run = |task: Task| {
        let query_revision = engine.set_query(task.query).expect("fixture query");
        let snapshot = wait_for(&engine, |snapshot| {
            snapshot.query_revision() == query_revision && snapshot.coverage() == Coverage::Complete
        });
        assert_eq!(snapshot.known_items(), CORPUS_ITEMS);
        assert_eq!(snapshot.evaluated_items(), snapshot.known_items());
        assert!(
            snapshot.limitations().is_empty(),
            "{label}: comparison requires a search without model limits"
        );
        TaskOutcome::from_snapshot(task, &snapshot, &engine, source.id())
    };
    let tasks = SEARCH_TASKS.iter().copied().map(run).collect();
    let protected = PROTECTED_TASKS.iter().copied().map(run).collect();
    engine.shutdown().expect("shutdown");
    RouteOutcome {
        label,
        tasks,
        protected,
    }
}

fn wait_for(engine: &Engine, accepts: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = engine.latest_snapshot().expect("snapshot");
        if accepts(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "fixture search timed out: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn test_config() -> EngineConfig {
    EngineConfig {
        profile: SearchProfile::default()
            .field_cost("stem", 0)
            .field_cost("name", 2)
            .field_cost("path", 8)
            .protect_original_exact("stem")
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        result_limit: NonZeroUsize::new(FULL_LIMIT).expect("fixture limit"),
        ..EngineConfig::default()
    }
}

fn fixture_dictionary() -> Vec<u8> {
    compact_dictionary_builder::build(HashMap::from([
        (
            "しょうかき".to_owned(),
            vec!["消化器".to_owned(), "消火器".to_owned()],
        ),
        ("ないか".to_owned(), vec!["内科".to_owned()]),
    ]))
}

fn fixture_provider() -> ProviderIdentity {
    ProviderIdentity::new("fixture-reading", "1", 1).expect("fixture provider")
}

fn reading(stem: &str, text: &str, provider: &ProviderIdentity) -> RepresentationInput {
    RepresentationInput::new(
        RepresentationKind::ReadingRomaji,
        text,
        vec![OriginSpan::new(
            FieldId::new("stem"),
            0,
            0..stem.len(),
            0..text.len(),
        )],
        provider.clone(),
        Confidence::CERTAIN,
        1,
    )
}

fn fixture_items(with_readings: bool) -> Vec<Item> {
    let provider = fixture_provider();
    [
        ("roman-exact", "Downloads/tamitti.jpg"),
        ("kana-name", "Downloads/たみっち.jpg"),
        ("long-gap", "Library/t-a-m-i-t-t-i/memo.txt"),
        ("digestive", "Documents/消化器内科.txt"),
        ("fire-extinguisher", "Documents/消火器内科.txt"),
        ("compound-with-separator", "記録/消化器・内科.txt"),
        ("reversed", "内科消化器.txt"),
        ("unknown-name", "桜町.txt"),
        ("dose-2", "2mg.txt"),
        ("dose-20", "20mg.txt"),
        ("version-12", "v1.2.txt"),
        ("version-13", "v1.3.txt"),
        ("language-c", "C.txt"),
        ("language-cpp", "C++.txt"),
    ]
    .into_iter()
    .map(|(key, path)| {
        let mut item = file_item(key, path);
        if with_readings {
            let name = path.rsplit('/').next().expect("file name");
            let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            let variants: &[&str] = match key {
                "kana-name" => &["tamitti"],
                "digestive" | "fire-extinguisher" => &["syokakinaika", "shoukakinaika"],
                "unknown-name" => &["sakuramachi"],
                _ => &[],
            };
            for &variant in variants {
                item = item.representation(reading(stem, variant, &provider));
            }
        }
        item
    })
    .collect()
}

fn file_item(key: &str, path: &str) -> Item {
    let name = path.rsplit('/').next().expect("name");
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    Item::new(key)
        .field("stem", stem)
        .field("name", name)
        .field("path", path)
}
