use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
#[cfg(test)]
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    Batch, CandidateText, Coverage, DictionarySegmentation, Engine, EngineConfig,
    EnrichmentCancellation, EnrichmentOutcome, EnrichmentQueue, Expansion, ExpansionError, Item,
    ItemId, ItemRevision, JapaneseExpander, MatchQuality, PendingQuery, ProducerEpoch,
    ProviderIdentity, QueryRevision, RepresentationError, RepresentationInput, RepresentationKind,
    RepresentationProvider, RepresentationState, RomanKanaExpander, RustMigemo, SearchProfile,
    SearchResult, SharedExpansion, Snapshot, Source, SourceId, SourceState, TransformationReason,
    TypoConfig, TypoExpanding,
};
use rustyline::completion::Completer;
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::{Hint, Hinter};
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{
    Cmd, ConditionalEventHandler, Config, EditMode, Editor, Event, EventContext, EventHandler,
    ExternalPrinter, Helper, KeyCode, KeyEvent, Modifiers, RepeatCount,
};

const DISPLAY_LIMIT: usize = 10;
const INITIAL_RESULT_LIMIT: usize = DISPLAY_LIMIT * 2;
const MAX_CLI_SEARCH_WORKERS: usize = 2;
const DISCOVERY_BATCH_SIZE: usize = 256;
const MIN_MIGEMO_TERM_SCALARS: usize = 3;
const SOURCE_ID: &str = "files";
const STEM_FIELD: &str = "stem";
const NAME_FIELD: &str = "name";
const EXTENSION_FIELD: &str = "extension";
const PARENT_FIELD: &str = "parent";
const PATH_FIELD: &str = "path";
const COMPOUND_EXTENSIONS: &[&str] = &[
    "tar.br", "tar.bz2", "tar.gz", "tar.lz", "tar.lz4", "tar.lzma", "tar.xz", "tar.zst",
];
const PENDING_QUERY_POLL_INTERVAL: Duration = Duration::from_millis(8);
const READING_TICKET_BATCH_INTERVAL: Duration = Duration::from_millis(8);
const REPAINT_COALESCE_INTERVAL: Duration = Duration::from_millis(2);
const REPAINT_MESSAGE: &str = "\x1b[A\n";
const MATCH_STYLE: &str = "\x1b[1;33m";
const DIM_STYLE: &str = "\x1b[2m";
const RESET_STYLE: &str = "\x1b[0m";

mod diagnostics;
mod reading;
mod walk;

use diagnostics::{CliTrace, Phase, TargetPhase};

const HELP: &str = r#"kasane - interactive fuzzy file finder

Usage:
  kasane
  kasane --dictionary PATH

Options:
  --dictionary PATH  Add Migemo dictionary expansion to kana reading search.
  -h, --help         Show this help.

Without a dictionary, standard romaji input can still match Japanese
filenames through their kana readings.

Keys:
  Up/Down, Ctrl-P/Ctrl-N  Move the selection; moving down loads more files.
  Enter                    Print the selected path.
  Esc, Ctrl-C              Cancel.

rustyline runs in Emacs mode, so its usual cursor movement, word movement,
kill, yank, and undo bindings remain available.
"#;

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
        Ok(RunOutcome::Selected(path)) => {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let mut stdout = io::stdout().lock();
                if stdout.write_all(path.as_os_str().as_bytes()).is_err()
                    || stdout.write_all(b"\n").is_err()
                {
                    return ExitCode::from(2);
                }
            }
            #[cfg(not(unix))]
            println!("{}", path.display());
            ExitCode::SUCCESS
        }
        Ok(RunOutcome::Cancelled) => ExitCode::from(1),
        Ok(RunOutcome::Help) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("kasane: {error}");
            ExitCode::from(2)
        }
    }
}

fn run<I>(args: I) -> Result<RunOutcome, String>
where
    I: IntoIterator<Item = OsString>,
{
    let action = parse_args(args)?;
    let CliAction::Run(options) = action else {
        return Ok(RunOutcome::Help);
    };

    let expander = load_expander(options.dictionary.as_deref())?;

    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("interactive mode requires stdin and stdout to be terminals".to_owned());
    }

    let root =
        env::current_dir().map_err(|error| format!("cannot read current directory: {error}"))?;
    let engine = Engine::new_indexed(cli_engine_config(), expander)
        .map_err(|error| format!("cannot start search engine: {error}"))?;

    let result = run_editor(&engine, root);
    let shutdown = engine
        .shutdown()
        .map_err(|error| format!("cannot stop search engine: {error}"));

    match (result, shutdown) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(outcome), Ok(())) => Ok(outcome),
    }
}

fn cli_engine_config() -> EngineConfig {
    EngineConfig {
        result_limit: NonZeroUsize::new(INITIAL_RESULT_LIMIT).expect("non-zero result limit"),
        worker_count: cli_search_worker_count(
            thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        ),
        profile: SearchProfile::default()
            .field_cost(STEM_FIELD, 0)
            .field_cost(NAME_FIELD, 2)
            .field_cost(EXTENSION_FIELD, 4)
            .field_cost(PARENT_FIELD, 6)
            .field_cost(PATH_FIELD, 8)
            .protect_original_exact(STEM_FIELD)
            .identifier_typo_field(STEM_FIELD, TypoConfig::for_ascii_identifier())
            .romaji_typo(TypoConfig::default())
            .default_field_cost(8),
        ..EngineConfig::default()
    }
}

fn cli_search_worker_count(available: NonZeroUsize) -> NonZeroUsize {
    NonZeroUsize::new(available.get().min(MAX_CLI_SEARCH_WORKERS))
        .expect("available parallelism and the CLI worker limit are non-zero")
}

fn run_editor(engine: &Engine, root: PathBuf) -> Result<RunOutcome, String> {
    let trace_path = env::var_os("KASANE_CLI_TRACE_PATH").map(PathBuf::from);
    let target_key = if trace_path.is_some() {
        trace_target_key(&root)?
    } else if env::var_os("KASANE_CLI_TRACE_TARGET_PATH").is_some() {
        return Err("KASANE_CLI_TRACE_TARGET_PATH requires KASANE_CLI_TRACE_PATH".to_owned());
    } else {
        None
    };
    let trace = trace_path
        .as_ref()
        .map(|_| Arc::new(CliTrace::new(target_key)));
    let source = engine
        .create_source(SOURCE_ID)
        .map_err(|error| format!("cannot create file source: {error}"))?;
    if let Some(target_key) = trace.as_ref().and_then(|trace| trace.target_key()) {
        let target_id = ItemId::new(SourceId::new(SOURCE_ID), target_key.to_os_string());
        engine
            .watch_candidate_timing(Some(&target_id))
            .map_err(|error| format!("cannot watch trace target: {error}"))?;
    }
    let shared = Arc::new(Shared::new_with_options(
        trace.clone(),
        env::var_os("KASANE_CLI_MATCH_DETAILS").is_some(),
    ));
    let config = Config::builder().edit_mode(EditMode::Emacs).build();
    let mut editor = Editor::<FinderHelper, DefaultHistory>::with_config(config)
        .map_err(|error| format!("cannot initialize terminal editor: {error}"))?;
    let printer = editor
        .create_external_printer()
        .map_err(|error| format!("cannot initialize terminal repainting: {error}"))?;
    editor.set_helper(Some(FinderHelper {
        shared: Arc::clone(&shared),
    }));
    bind_keys(&mut editor, &shared);

    let (repaint_tx, repaint_rx) = mpsc::sync_channel(1);
    let repaint_shared = Arc::clone(&shared);
    let repaint_worker = thread::Builder::new()
        .name("kasane-cli-repaint".to_owned())
        .spawn(move || repaint_loop(printer, repaint_rx, repaint_shared))
        .map_err(|error| format!("cannot start terminal repaint task: {error}"))?;
    let search_engine = engine.clone();
    let search_shared = Arc::clone(&shared);
    let reading_repaint = repaint_tx.clone();
    let search_worker = match thread::Builder::new()
        .name("kasane-cli-search".to_owned())
        .spawn(move || search_loop(search_engine, search_shared, repaint_tx))
    {
        Ok(worker) => worker,
        Err(error) => {
            let _ = repaint_worker.join();
            return Err(format!("cannot start search task: {error}"));
        }
    };
    let (reading_tx, reading_rx) = mpsc::channel::<Vec<ReadingTicket>>();
    let reading_source = source.clone();
    let reading_shared = Arc::clone(&shared);
    let reading_worker = match thread::Builder::new()
        .name("kasane-cli-reading-tickets".to_owned())
        .spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                reading_rx,
                reading_repaint,
                reading::JapaneseReadingProvider::new,
                reading::JapaneseReadingProvider::selection_diagnostics,
            )
        }) {
        Ok(worker) => worker,
        Err(error) => {
            shared.stop();
            let _ = search_worker.join();
            let _ = repaint_worker.join();
            return Err(format!("cannot start reading ticket task: {error}"));
        }
    };
    let discovery_shared = Arc::clone(&shared);
    let discovery_worker = match thread::Builder::new()
        .name("kasane-cli-discovery".to_owned())
        .spawn(move || discover_files_with_tickets(root, source, discovery_shared, reading_tx))
    {
        Ok(worker) => worker,
        Err(error) => {
            shared.stop();
            let _ = reading_worker.join();
            let _ = search_worker.join();
            let _ = repaint_worker.join();
            return Err(format!("cannot start file discovery task: {error}"));
        }
    };

    let input = editor.readline("> ");
    // The external printer shares a bounded channel with the editor. Close
    // its receiver before joining the repaint worker after readline exits.
    drop(editor);
    let outcome = match input {
        Ok(query) => Ok(shared
            .selected_path(&query)
            .map_or(RunOutcome::Cancelled, RunOutcome::Selected)),
        Err(ReadlineError::Interrupted | ReadlineError::Eof) => Ok(RunOutcome::Cancelled),
        Err(error) => Err(format!("terminal input failed: {error}")),
    };

    shared.stop();
    let discovery_result = discovery_worker
        .join()
        .map_err(|_| "file discovery task panicked".to_owned());
    let reading_result = reading_worker
        .join()
        .map_err(|_| "reading ticket task panicked".to_owned());
    let search_result = search_worker
        .join()
        .map_err(|_| "search task panicked".to_owned());
    let repaint_result = repaint_worker
        .join()
        .map_err(|_| "terminal repaint task panicked".to_owned());
    shared.record_reading_outcome_summary();
    let trace_result = if let (Some(trace), Some(path)) = (trace, trace_path) {
        trace
            .write_to(&path)
            .map_err(|error| format!("cannot write CLI phase trace {}: {error}", path.display()))
    } else {
        Ok(())
    };
    repaint_result?;
    search_result?;
    discovery_result??;
    reading_result?;
    trace_result?;
    outcome
}

fn trace_target_key(root: &Path) -> Result<Option<OsString>, String> {
    let Some(raw) = env::var_os("KASANE_CLI_TRACE_TARGET_PATH") else {
        return Ok(None);
    };
    normalize_trace_target_key(root, Path::new(&raw)).map(Some)
}

fn normalize_trace_target_key(root: &Path, requested: &Path) -> Result<OsString, String> {
    let relative = if requested.is_absolute() {
        requested
            .strip_prefix(root)
            .map_err(|_| "trace target must be under the search root".to_owned())?
    } else {
        requested
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err("trace target must be a file path relative to the search root".to_owned());
    }
    Ok(relative.as_os_str().to_os_string())
}

fn bind_keys(editor: &mut Editor<FinderHelper, DefaultHistory>, shared: &Arc<Shared>) {
    for key in [KeyEvent(KeyCode::Up, Modifiers::NONE), KeyEvent::ctrl('P')] {
        editor.bind_sequence(
            key,
            EventHandler::Conditional(Box::new(SelectHandler {
                shared: Arc::clone(shared),
                direction: Direction::Previous,
            })),
        );
    }
    for key in [
        KeyEvent(KeyCode::Down, Modifiers::NONE),
        KeyEvent::ctrl('N'),
    ] {
        editor.bind_sequence(
            key,
            EventHandler::Conditional(Box::new(SelectHandler {
                shared: Arc::clone(shared),
                direction: Direction::Next,
            })),
        );
    }
    editor.bind_sequence(
        KeyEvent(KeyCode::Enter, Modifiers::NONE),
        EventHandler::Conditional(Box::new(AcceptHandler {
            shared: Arc::clone(shared),
        })),
    );
    editor.bind_sequence(
        KeyEvent(KeyCode::Right, Modifiers::NONE),
        EventHandler::Conditional(Box::new(IgnoreHintCompletionHandler)),
    );
}

fn search_loop(engine: Engine, shared: Arc<Shared>, repaint_tx: SyncSender<()>) {
    let mut active: Option<ActiveSearch> = None;
    #[cfg(test)]
    let force_poll = env::var_os("KASANE_CLI_BENCH_LEGACY_POLL").is_some();
    #[cfg(not(test))]
    let force_poll = false;
    let notifier_alive = Arc::new(AtomicBool::new(false));
    let subscription = if force_poll {
        None
    } else {
        engine.subscribe().ok()
    };
    let notifier = subscription.and_then(|subscription| {
        let shared = Arc::clone(&shared);
        let alive = Arc::clone(&notifier_alive);
        let (stop_tx, stop_rx) = crossbeam_channel::bounded(1);
        thread::Builder::new()
            .name("kasane-cli-snapshot-notifier".to_owned())
            .spawn(move || {
                alive.store(true, Ordering::Release);
                while !shared.is_stopped() {
                    match subscription.recv_or_cancel(&stop_rx) {
                        Ok(Some(_)) => shared.notify_snapshot(),
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                alive.store(false, Ordering::Release);
                shared.notify_snapshot();
            })
            .ok()
            .map(|worker| (worker, stop_tx))
    });
    let target_id = shared.trace.as_ref().and_then(|trace| {
        trace
            .target_key()
            .map(|key| ItemId::new(SourceId::new(SOURCE_ID), key.to_os_string()))
    });

    loop {
        #[cfg(test)]
        shared
            .search_loop_iterations
            .fetch_add(1, Ordering::Relaxed);
        let wake_epoch = shared.wake.epoch.load(Ordering::Acquire);
        if shared.is_stopped() {
            break;
        }

        if let Some(limit_request) = shared.take_limit_request() {
            let started = Instant::now();
            match engine.set_result_limit(limit_request.limit) {
                Ok(()) => {
                    shared.record(
                        Phase::ResultLimitGrow,
                        limit_request.search.generation,
                        started.elapsed(),
                        limit_request.limit.get(),
                    );
                    match engine.latest_snapshot() {
                        Ok(snapshot) => {
                            if shared.publish_snapshot(&limit_request.search, &snapshot) {
                                let _ = repaint_tx.try_send(());
                            }
                        }
                        Err(error) => {
                            if shared.publish_error(&limit_request.search, error.to_string()) {
                                let _ = repaint_tx.try_send(());
                            }
                        }
                    }
                }
                Err(error) => {
                    if shared.publish_error(&limit_request.search, error.to_string()) {
                        let _ = repaint_tx.try_send(());
                    }
                }
            }
        }

        if let Some(request) = shared.take_request() {
            let submit_started = Instant::now();
            let submitted = engine.submit_query(request.query.clone());
            shared.record(
                Phase::QuerySubmit,
                request.generation,
                submit_started.elapsed(),
                1,
            );
            match submitted {
                Ok(pending) => {
                    active = Some(ActiveSearch {
                        request,
                        pending: Some(pending),
                        revision: None,
                        last_sequence: None,
                        target_last_visible_revision: None,
                        submitted_at: submit_started,
                    });
                }
                Err(error) => {
                    if shared.publish_error(&request, error.to_string()) {
                        let _ = repaint_tx.try_send(());
                    }
                    active = None;
                }
            }
        }

        let mut stop_active_search = false;
        let mut repaint_needed = false;
        if let Some(search) = active.as_mut() {
            if let Some(pending) = search.pending.as_ref() {
                match pending.try_recv() {
                    Ok(Some(revision)) => {
                        shared.record(
                            Phase::QueryReady,
                            search.request.generation,
                            search.submitted_at.elapsed(),
                            1,
                        );
                        search.revision = Some(revision);
                        search.pending = None;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        repaint_needed = shared.publish_error(&search.request, error.to_string());
                        stop_active_search = true;
                    }
                }
            }

            if let Some(revision) = search.revision {
                let snapshot_started = Instant::now();
                match engine.latest_snapshot() {
                    Ok(snapshot)
                        if snapshot.query_revision() == revision
                            && search.last_sequence != Some(snapshot.sequence().get()) =>
                    {
                        shared.record(
                            Phase::SnapshotFetch,
                            search.request.generation,
                            snapshot_started.elapsed(),
                            snapshot.results().len(),
                        );
                        search.last_sequence = Some(snapshot.sequence().get());
                        let publish_started = Instant::now();
                        let published = shared.publish_snapshot(&search.request, &snapshot);
                        repaint_needed |= published;
                        if published {
                            shared.record(
                                Phase::SnapshotPublish,
                                search.request.generation,
                                publish_started.elapsed(),
                                snapshot.results().len(),
                            );
                            if let (Some(trace), Some(id)) = (&shared.trace, &target_id) {
                                let visible_revision = snapshot
                                    .results()
                                    .iter()
                                    .find(|result| result.item_id() == id)
                                    .map(SearchResult::item_revision);
                                let newly_visible = visible_revision.is_some()
                                    && visible_revision != search.target_last_visible_revision;
                                let terminal = snapshot.coverage() == Coverage::Complete
                                    && shared.discovery_is_terminal()
                                    && shared.reading_is_terminal()
                                    && snapshot.representation_states().iter().all(|(_, state)| {
                                        !matches!(state, RepresentationState::Building { .. })
                                    });
                                if newly_visible || terminal {
                                    // A large on-demand probe must not hold back the repaint
                                    // whose Snapshot triggered this diagnostic.
                                    if repaint_needed {
                                        let queued = repaint_tx.try_send(()).is_ok();
                                        shared.record_current(
                                            Phase::RepaintQueue,
                                            Duration::ZERO,
                                            usize::from(queued),
                                        );
                                        repaint_needed = false;
                                    }
                                    let diagnostic_started = Instant::now();
                                    if let Ok(diagnostic) = engine.diagnose_candidate(id, revision)
                                        && diagnostic.snapshot_current
                                    {
                                        trace.record_target_diagnostic(
                                            search.request.generation,
                                            &diagnostic,
                                            diagnostic_started.elapsed(),
                                        );
                                        if newly_visible {
                                            search.target_last_visible_revision = visible_revision;
                                        }
                                    }
                                }
                            }
                        }
                        stop_active_search = snapshot.coverage() == Coverage::Complete
                            && shared.discovery_is_terminal()
                            && shared.reading_is_terminal()
                            && snapshot.representation_states().iter().all(|(_, state)| {
                                !matches!(state, RepresentationState::Building { .. })
                            });
                    }
                    Ok(_) => {}
                    Err(error) => {
                        repaint_needed = shared.publish_error(&search.request, error.to_string());
                        stop_active_search = true;
                    }
                }
            }
        }

        if stop_active_search {
            active = None;
        }
        if repaint_needed {
            let queued = repaint_tx.try_send(()).is_ok();
            shared.record_current(Phase::RepaintQueue, Duration::ZERO, usize::from(queued));
        }

        let poll = active.is_some()
            && (!notifier_alive.load(Ordering::Acquire)
                || active
                    .as_ref()
                    .is_some_and(|search| search.pending.is_some()));
        shared.wait_for_work(wake_epoch, poll.then_some(PENDING_QUERY_POLL_INTERVAL));
    }
    if let Some((notifier, stop_tx)) = notifier {
        let _ = stop_tx.try_send(());
        let _ = notifier.join();
    }
}

fn repaint_loop<P>(mut printer: P, repaint: Receiver<()>, shared: Arc<Shared>)
where
    P: ExternalPrinter,
{
    let mut last_print = None::<Instant>;
    let mut last_generation = None::<u64>;
    while repaint.recv().is_ok() {
        let generation = shared.lock().generation;
        if last_generation == Some(generation)
            && let Some(previous) = last_print
        {
            let remaining =
                (previous + REPAINT_COALESCE_INTERVAL).saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                thread::sleep(remaining);
            }
        }
        // The printer reads the current Shared view. A single repaint after
        // the interval therefore covers every Snapshot received meanwhile.
        while repaint.try_recv().is_ok() {}
        let started = Instant::now();
        let printed = printer.print(REPAINT_MESSAGE.to_owned()).is_ok();
        last_print = Some(Instant::now());
        last_generation = Some(generation);
        shared.record_current(Phase::RepaintPrint, started.elapsed(), usize::from(printed));
        if !printed {
            break;
        }
    }
}

struct TimedProvider<P> {
    inner: P,
    trace: Arc<CliTrace>,
}

struct SharedProvider<P>(Arc<P>);

impl<P: RepresentationProvider> RepresentationProvider for SharedProvider<P> {
    fn identity(&self) -> &ProviderIdentity {
        self.0.identity()
    }

    fn supports_field(&self, field: &kasane_engine::FieldId) -> bool {
        self.0.supports_field(field)
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        self.0.representations(candidate)
    }
}

impl<P: RepresentationProvider> RepresentationProvider for TimedProvider<P> {
    fn identity(&self) -> &ProviderIdentity {
        self.inner.identity()
    }

    fn supports_field(&self, field: &kasane_engine::FieldId) -> bool {
        self.inner.supports_field(field)
    }

    fn representations(
        &self,
        candidate: CandidateText<'_>,
    ) -> Result<Vec<RepresentationInput>, RepresentationError> {
        let is_target = candidate
            .item_id()
            .is_some_and(|id| self.trace.is_target_key(id.key()));
        let started = Instant::now();
        let result = self.inner.representations(candidate);
        self.trace.record(
            Phase::ReadingAnalysis,
            0,
            started.elapsed(),
            result.as_ref().map_or(0, Vec::len),
        );
        if is_target {
            self.trace.record_target(
                if result.is_ok() {
                    TargetPhase::ReadingAnalysis
                } else {
                    TargetPhase::ReadingAnalysisFailed
                },
                0,
                started.elapsed(),
                result.as_ref().map_or(0, Vec::len),
                None,
                None,
            );
        }
        result
    }
}

#[derive(Debug)]
struct ReadingTicket {
    id: ItemId,
    revision: ItemRevision,
    epoch: ProducerEpoch,
    store_revision: u64,
}

impl ReadingTicket {
    fn retained_lower_bound(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.id.key().as_encoded_bytes().len()
            + self.id.source().as_str().len()
    }
}

enum ReadingSink<'a> {
    None,
    #[cfg(test)]
    Queue(&'a EnrichmentQueue),
    Tickets(&'a Sender<Vec<ReadingTicket>>, &'a Shared),
}

fn reading_failed(
    source: &Source,
    shared: &Shared,
    repaint: &SyncSender<()>,
    error: String,
    generation: u64,
) {
    shared.publish_reading_error(error.clone());
    let _ = source.set_representation_state(RepresentationState::Failed {
        generation,
        detail: error,
    });
    let _ = repaint.try_send(());
}

fn run_reading_tickets<P: RepresentationProvider>(
    source: Source,
    shared: Arc<Shared>,
    receiver: Receiver<Vec<ReadingTicket>>,
    repaint: SyncSender<()>,
    initialize: impl FnOnce() -> Result<P, String>,
    selection_report: impl Fn(&P) -> reading::ReadingSelectionDiagnostics,
) {
    let provider_started = Instant::now();
    let provider = match initialize() {
        Ok(provider) => Arc::new(provider),
        Err(error) => {
            shared.record(Phase::ReadingProviderInit, 0, provider_started.elapsed(), 0);
            reading_failed(
                &source,
                &shared,
                &repaint,
                format!("cannot initialize Japanese readings: {error}"),
                0,
            );
            return;
        }
    };
    shared.record(Phase::ReadingProviderInit, 0, provider_started.elapsed(), 1);
    if shared.is_stopped() {
        return;
    }
    let generation = provider.identity().generation();
    let queue_started = Instant::now();
    let queue_result = if let Some(trace) = &shared.trace {
        let publish_trace = Arc::clone(trace);
        let outcome_shared = Arc::clone(&shared);
        EnrichmentQueue::new_with_observers(
            source.clone(),
            TimedProvider {
                inner: SharedProvider(Arc::clone(&provider)),
                trace: Arc::clone(trace),
            },
            move |writer_wait, items| {
                publish_trace.record(Phase::ReadingPublishWriterWait, 0, writer_wait, items);
            },
            move |id, revision, _, outcome| {
                outcome_shared.publish_reading_outcome(id, revision, outcome, None)
            },
        )
    } else {
        let outcome_shared = Arc::clone(&shared);
        EnrichmentQueue::new_with_outcome_observer(
            source.clone(),
            SharedProvider(Arc::clone(&provider)),
            move |id, revision, _, outcome| {
                outcome_shared.publish_reading_outcome(id, revision, outcome, None)
            },
        )
    };
    shared.record(
        Phase::ReadingQueueStart,
        0,
        queue_started.elapsed(),
        usize::from(queue_result.is_ok()),
    );
    let queue = match queue_result {
        Ok(queue) => queue,
        Err(error) => {
            reading_failed(
                &source,
                &shared,
                &repaint,
                format!("cannot start Japanese reading worker: {error}"),
                generation,
            );
            return;
        }
    };
    shared.register_reading_cancellation(queue.cancellation_handle());
    shared.publish_reading_active();
    let _ = repaint.try_send(());
    let mut admission_error = None;
    while !shared.is_stopped() {
        let tickets = match receiver.recv_timeout(READING_TICKET_BATCH_INTERVAL) {
            Ok(tickets) => tickets,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let admission_started = Instant::now();
        let validation_started = Instant::now();
        let checks = tickets
            .iter()
            .map(|ticket| (&ticket.id, ticket.revision, ticket.epoch))
            .collect::<Vec<_>>();
        let current = match source.validate_registered_tickets(&checks) {
            Ok(current) => current,
            Err(error) => {
                admission_error =
                    Some(format!("cannot validate Japanese reading tickets: {error}"));
                break;
            }
        };
        shared.record(
            Phase::ReadingTicketValidate,
            0,
            validation_started.elapsed(),
            current.len(),
        );
        let mut admitted = 0;
        for (ticket, current) in tickets.into_iter().zip(current) {
            if shared.is_stopped() {
                break;
            }
            let ticket_bytes = ticket.retained_lower_bound();
            if !current {
                shared.publish_reading_outcome(
                    &ticket.id,
                    ticket.revision,
                    EnrichmentOutcome::Stale,
                    Some(ticket.store_revision),
                );
                shared.publish_reading_ticket_consumed(1, ticket_bytes);
                continue;
            }
            let item = file_item(PathBuf::from(ticket.id.key().to_os_string()));
            let is_target = shared
                .trace
                .as_ref()
                .is_some_and(|trace| trace.is_target_key(ticket.id.key()));
            let started = Instant::now();
            let ticket_id = ticket.id.clone();
            let ticket_revision = ticket.revision;
            let mut was_waiting = false;
            let admission_result = queue.enqueue_registered_interruptible_owned_with_wait(
                item,
                ticket.id,
                ticket.revision,
                ticket.epoch,
                || shared.is_stopped(),
                || {
                    was_waiting = true;
                    shared.publish_reading_retry_pending(&ticket_id, ticket_revision);
                },
            );
            if was_waiting {
                shared.publish_reading_retry_resolved(ticket_revision);
            }
            if let Err(error) = admission_result {
                if matches!(error, kasane_engine::EnrichmentError::Cancelled) && shared.is_stopped()
                {
                    shared.publish_reading_outcome(
                        &ticket_id,
                        ticket_revision,
                        EnrichmentOutcome::Cancelled,
                        Some(ticket.store_revision),
                    );
                    shared.publish_reading_ticket_consumed(1, ticket_bytes);
                    break;
                }
                shared.publish_reading_outcome(
                    &ticket_id,
                    ticket_revision,
                    EnrichmentOutcome::RegistrationRejected,
                    Some(ticket.store_revision),
                );
                shared.publish_reading_ticket_consumed(1, ticket_bytes);
                admission_error = Some(format!("cannot queue Japanese readings: {error}"));
                break;
            }
            admitted += 1;
            shared.publish_reading_queued(ticket_revision);
            shared.publish_reading_ticket_consumed(1, ticket_bytes);
            if is_target && let Some(trace) = &shared.trace {
                trace.record_target(
                    TargetPhase::ReadingQueued,
                    0,
                    started.elapsed(),
                    1,
                    Some(ticket.store_revision),
                    None,
                );
            }
        }
        shared.record(
            Phase::ReadingQueueAdmission,
            0,
            admission_started.elapsed(),
            admitted,
        );
        shared.record(
            Phase::ReadingTicketBacklogBytes,
            0,
            Duration::ZERO,
            shared.reading_ticket_bytes(),
        );
        let _ = repaint.try_send(());
        if admission_error.is_some() {
            break;
        }
    }
    let drain_started = Instant::now();
    let shutdown = if shared.is_stopped() {
        queue.cancel_shutdown().map(|_| None)
    } else {
        queue.shutdown_report().map(Some)
    };
    shared.record(
        Phase::ReadingDrain,
        0,
        drain_started.elapsed(),
        usize::from(shutdown.is_ok()),
    );
    shared.record_terminal(
        Phase::ReadingTicketPeakBytes,
        0,
        Duration::ZERO,
        shared.peak_reading_ticket_bytes(),
    );
    if let Some(error) = admission_error {
        reading_failed(&source, &shared, &repaint, error, generation);
    } else {
        shared.publish_reading_selection(selection_report(&provider));
        match shutdown {
            Err(error) => reading_failed(
                &source,
                &shared,
                &repaint,
                format!("cannot stop Japanese reading worker: {error}"),
                generation,
            ),
            Ok(Some(RepresentationState::Failed { detail, .. })) => {
                reading_failed(&source, &shared, &repaint, detail, generation);
            }
            Ok(Some(RepresentationState::Ready { .. })) if !shared.is_stopped() => {
                match shared.publish_reading_ready() {
                    Ok(()) => {
                        let _ = repaint.try_send(());
                    }
                    Err(error) => reading_failed(&source, &shared, &repaint, error, generation),
                }
            }
            Ok(Some(RepresentationState::Building { .. } | RepresentationState::Disabled)) => {
                reading_failed(
                    &source,
                    &shared,
                    &repaint,
                    "Japanese reading worker stopped without a final state".to_owned(),
                    generation,
                );
            }
            Ok(None | Some(RepresentationState::Ready { .. })) => {}
        }
    }
}

fn discover_files_with_tickets(
    root: PathBuf,
    source: Source,
    shared: Arc<Shared>,
    sender: Sender<Vec<ReadingTicket>>,
) -> Result<(), String> {
    let mut pending = Vec::with_capacity(DISCOVERY_BATCH_SIZE);
    let mut indexed = 0;
    let mut apply_error = None;

    let result = walk_files(
        &root,
        || shared.is_stopped(),
        |path| {
            pending.push(path);
            if pending.len() < DISCOVERY_BATCH_SIZE {
                return true;
            }
            let sink = if shared.readings_failed() {
                ReadingSink::None
            } else {
                ReadingSink::Tickets(&sender, &shared)
            };
            match apply_discovery_batch(&source, &mut pending, sink, shared.trace.as_deref()) {
                Ok(applied) => {
                    indexed += applied;
                    shared.publish_discovery_progress(indexed);
                    true
                }
                Err(error) => {
                    apply_error = Some(error);
                    false
                }
            }
        },
        shared.trace.as_deref(),
    );

    if shared.is_stopped() {
        return Ok(());
    }
    if let Some(error) = apply_error {
        return fail_discovery(&source, &shared, error);
    }
    let stats = match result {
        Ok(stats) => stats,
        Err(error) => {
            return fail_discovery(
                &source,
                &shared,
                format!("cannot enumerate {}: {error}", root.display()),
            );
        }
    };
    if stats.cancelled {
        return Ok(());
    }

    if !pending.is_empty() {
        let sink = if shared.readings_failed() {
            ReadingSink::None
        } else {
            ReadingSink::Tickets(&sender, &shared)
        };
        match apply_discovery_batch(&source, &mut pending, sink, shared.trace.as_deref()) {
            Ok(applied) => indexed += applied,
            Err(error) => return fail_discovery(&source, &shared, error),
        }
    }
    shared.publish_discovery_ready(indexed, stats);
    shared.record(Phase::DiscoveryReady, 0, Duration::ZERO, indexed);
    if let Err(error) = source.set_state(SourceState::Ready) {
        return fail_discovery(
            &source,
            &shared,
            format!("cannot finish file indexing: {error}"),
        );
    }
    Ok(())
}

fn apply_discovery_batch(
    source: &Source,
    paths: &mut Vec<PathBuf>,
    sink: ReadingSink<'_>,
    trace: Option<&CliTrace>,
) -> Result<usize, String> {
    let applied = paths.len();
    let build_started = Instant::now();
    let mut batch = Batch::new();
    let mut eligible = HashSet::<OsString>::new();
    let mut target_registered = false;
    let mut target_eligible = false;
    for path in paths.drain(..) {
        let item = file_item(path);
        let is_target = trace.is_some_and(|trace| trace.is_target_key(item.key()));
        target_registered |= is_target;
        let needs_reading = !matches!(&sink, ReadingSink::None)
            && item.fields().iter().any(|field| {
                matches!(field.id().as_str(), STEM_FIELD | NAME_FIELD | PARENT_FIELD)
                    && field
                        .values()
                        .first()
                        .is_some_and(|stem| reading::contains_han(stem))
            });
        if needs_reading {
            target_eligible |= is_target;
            eligible.insert(item.key().to_os_string());
        }
        batch = batch.upsert(item);
    }
    if let Some(trace) = trace {
        trace.record(
            Phase::DiscoveryBatchBuild,
            0,
            build_started.elapsed(),
            applied,
        );
    }
    if !matches!(&sink, ReadingSink::None) {
        let register_started = Instant::now();
        let (ack, epoch, revisions) = source
            .apply_batch_with_item_revisions(batch)
            .map_err(|error| format!("cannot index files: {error}"))?;
        if let Some(trace) = trace {
            trace.record(
                Phase::OriginalRegister,
                0,
                register_started.elapsed(),
                applied,
            );
            if target_registered {
                trace.record_target(
                    TargetPhase::OriginalRegistered,
                    0,
                    register_started.elapsed(),
                    1,
                    Some(ack.store_revision.get()),
                    None,
                );
                if !target_eligible {
                    trace.record_target(
                        TargetPhase::ReadingIneligible,
                        0,
                        Duration::ZERO,
                        0,
                        Some(ack.store_revision.get()),
                        None,
                    );
                }
            }
        }
        let mut tickets = Vec::with_capacity(eligible.len());
        for (id, revision) in revisions {
            if eligible.remove(id.key()) {
                tickets.push(ReadingTicket {
                    id,
                    revision,
                    epoch,
                    store_revision: ack.store_revision.get(),
                });
            }
        }
        match sink {
            #[cfg(test)]
            ReadingSink::Queue(queue) => {
                let enqueue_started = Instant::now();
                let queued = tickets.len();
                for ticket in tickets {
                    let is_target = trace.is_some_and(|trace| trace.is_target_key(ticket.id.key()));
                    let ticket_started = Instant::now();
                    let item = file_item(PathBuf::from(ticket.id.key().to_os_string()));
                    queue
                        .enqueue_registered_blocking_owned(
                            item,
                            ticket.id,
                            ticket.revision,
                            ticket.epoch,
                        )
                        .map_err(|error| format!("cannot queue Japanese readings: {error}"))?;
                    if is_target && let Some(trace) = trace {
                        trace.record_target(
                            TargetPhase::ReadingQueued,
                            0,
                            ticket_started.elapsed(),
                            1,
                            Some(ticket.store_revision),
                            None,
                        );
                    }
                }
                if let Some(trace) = trace {
                    trace.record(
                        Phase::ReadingQueueAdmission,
                        0,
                        enqueue_started.elapsed(),
                        queued,
                    );
                }
            }
            ReadingSink::Tickets(sender, shared) => {
                let send_started = Instant::now();
                let count = tickets.len();
                shared.publish_reading_ineligible(applied.saturating_sub(count));
                if count > 0 {
                    let ticket_bytes = tickets
                        .iter()
                        .map(ReadingTicket::retained_lower_bound)
                        .sum();
                    shared.publish_reading_registered(&tickets, ticket_bytes);
                    if shared.readings_failed() {
                        for ticket in tickets {
                            shared.publish_reading_outcome(
                                &ticket.id,
                                ticket.revision,
                                EnrichmentOutcome::RegistrationRejected,
                                Some(ticket.store_revision),
                            );
                            shared
                                .publish_reading_ticket_consumed(1, ticket.retained_lower_bound());
                        }
                    } else if let Err(failed) = sender.send(tickets) {
                        for ticket in failed.0 {
                            shared.publish_reading_outcome(
                                &ticket.id,
                                ticket.revision,
                                EnrichmentOutcome::RegistrationRejected,
                                Some(ticket.store_revision),
                            );
                            shared
                                .publish_reading_ticket_consumed(1, ticket.retained_lower_bound());
                        }
                        shared.publish_reading_error(
                            "Japanese reading ticket task is unavailable".to_owned(),
                        );
                    }
                }
                if let Some(trace) = trace {
                    trace.record(Phase::ReadingTicketSend, 0, send_started.elapsed(), count);
                    trace.record(
                        Phase::ReadingTicketBacklogBytes,
                        0,
                        Duration::ZERO,
                        shared.reading_ticket_bytes(),
                    );
                }
            }
            ReadingSink::None => unreachable!("registered a reading ticket without a sink"),
        }
    } else {
        let register_started = Instant::now();
        let ack = source
            .apply_batch(batch)
            .map_err(|error| format!("cannot index files: {error}"))?;
        if let Some(trace) = trace {
            trace.record(
                Phase::OriginalRegister,
                0,
                register_started.elapsed(),
                applied,
            );
            if target_registered {
                trace.record_target(
                    TargetPhase::OriginalRegistered,
                    0,
                    register_started.elapsed(),
                    1,
                    Some(ack.store_revision.get()),
                    None,
                );
                trace.record_target(
                    TargetPhase::ReadingDisabled,
                    0,
                    Duration::ZERO,
                    0,
                    Some(ack.store_revision.get()),
                    None,
                );
            }
        }
    }
    Ok(applied)
}

fn file_item(path: PathBuf) -> Item {
    let candidate = path.as_path();
    let name = candidate
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let stem = candidate
        .file_stem()
        .unwrap_or_else(|| OsStr::new(&name))
        .to_string_lossy()
        .into_owned();
    let display = path.to_string_lossy().into_owned();
    let parent = candidate
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    let extensions = file_extensions(candidate, &name);
    let mut item = Item::new(path.into_os_string())
        .field(STEM_FIELD, stem)
        .field(NAME_FIELD, name)
        .field(PATH_FIELD, display);
    if !extensions.is_empty() {
        item = item.field_values(EXTENSION_FIELD, extensions);
    }
    if let Some(parent) = parent {
        item = item.field(PARENT_FIELD, parent);
    }
    item
}

fn file_extensions(path: &Path, name: &str) -> Vec<String> {
    let Some(simple) = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .filter(|extension| !extension.is_empty())
    else {
        return Vec::new();
    };
    let mut extensions = vec![simple];
    let lowercase = name.to_ascii_lowercase();
    if let Some(compound) = COMPOUND_EXTENSIONS.iter().find_map(|extension| {
        lowercase
            .strip_suffix(extension)
            .filter(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
            .map(|_| name[name.len() - extension.len()..].to_owned())
    }) {
        extensions.push(compound);
    }
    extensions
}

fn fail_discovery(source: &Source, shared: &Shared, error: String) -> Result<(), String> {
    shared.publish_discovery_error(error.clone());
    source
        .set_state(SourceState::Failed(error.clone()))
        .map_err(|state_error| {
            format!("{error}; cannot record discovery failure: {state_error}")
        })?;
    Err(error)
}

#[derive(Debug)]
enum CliAction {
    Help,
    Run(CliOptions),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    dictionary: Option<PathBuf>,
}

fn parse_args<I>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let mut options = CliOptions::default();

    while let Some(argument) = args.next() {
        if argument == OsStr::new("-h") || argument == OsStr::new("--help") {
            return Ok(CliAction::Help);
        }
        if argument == OsStr::new("--dictionary") {
            if options.dictionary.is_some() {
                return Err("--dictionary may only be specified once".to_owned());
            }
            let path = args
                .next()
                .ok_or_else(|| "--dictionary requires a path".to_owned())?;
            options.dictionary = Some(PathBuf::from(path));
            continue;
        }
        return Err(format!(
            "unknown argument `{}`; try --help",
            argument.to_string_lossy()
        ));
    }

    Ok(CliAction::Run(options))
}

#[derive(Debug)]
enum CliExpander {
    RomanKana(RomanKanaExpander),
    Migemo(Box<TypoExpanding<RustMigemo>>),
}

impl JapaneseExpander for CliExpander {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        match self {
            Self::RomanKana(expander) => expander.expand(term, emit),
            Self::Migemo(expander) if should_expand_migemo(term) => expander.expand(term, emit),
            // The CLI keeps short input (up to two Unicode scalars) on
            // QueryCompiler's literal path to avoid an expansion blow-up while
            // the user is still typing; Migemo starts at the third scalar.
            Self::Migemo(_) => Ok(()),
        }
    }

    fn shared_mixed_kana_segments<'a>(&'a self, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
        match self {
            Self::RomanKana(expander) => expander.shared_mixed_kana_segments(term),
            Self::Migemo(expander) if should_expand_migemo(term) => {
                expander.shared_mixed_kana_segments(term)
            }
            Self::Migemo(_) => None,
        }
    }

    fn expand_for_query(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        match self {
            Self::RomanKana(expander) => expander.expand_for_query(term, emit, emit_shared),
            Self::Migemo(expander) if should_expand_migemo(term) => {
                expander.expand_for_query(term, emit, emit_shared)
            }
            Self::Migemo(_) => Ok(()),
        }
    }

    fn shared_expansions_for_query(
        &self,
        term: &str,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        match self {
            Self::RomanKana(expander) => expander.shared_expansions_for_query(term, emit_shared),
            Self::Migemo(expander) if should_expand_migemo(term) => {
                expander.shared_expansions_for_query(term, emit_shared)
            }
            Self::Migemo(_) => Ok(()),
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Self::RomanKana(expander) => expander.generation(),
            Self::Migemo(expander) => expander.generation(),
        }
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        match self {
            Self::RomanKana(expander) => expander.retained_payload_bytes(),
            Self::Migemo(expander) => expander.retained_payload_bytes(),
        }
    }
}

fn should_expand_migemo(term: &str) -> bool {
    term.chars().count() >= MIN_MIGEMO_TERM_SCALARS
}

fn load_expander(dictionary: Option<&Path>) -> Result<CliExpander, String> {
    let Some(dictionary) = dictionary else {
        return Ok(CliExpander::RomanKana(RomanKanaExpander::standard()));
    };
    RustMigemo::load(dictionary)
        .map(|expander| expander.with_dictionary_segmentation(DictionarySegmentation::TWO_PART))
        .map(TypoExpanding::new)
        .map(Box::new)
        .map(CliExpander::Migemo)
        .map_err(|error| format!("cannot load dictionary {}: {error}", dictionary.display()))
}

#[derive(Debug, PartialEq, Eq)]
enum RunOutcome {
    Selected(PathBuf),
    Cancelled,
    Help,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DiscoveryStats {
    skipped_unreadable: usize,
    cancelled: bool,
}

fn walk_files(
    root: &Path,
    should_stop: impl FnMut() -> bool,
    visit: impl FnMut(PathBuf) -> bool,
    trace: Option<&CliTrace>,
) -> io::Result<DiscoveryStats> {
    let stats = walk::walk_files(
        root,
        walk::WalkOptions::round_robin(),
        should_stop,
        |relative| {
            if let Some(trace) = trace
                && trace.is_target_key(relative.as_os_str())
            {
                trace.record_target(
                    TargetPhase::FileDiscovered,
                    0,
                    Duration::ZERO,
                    1,
                    None,
                    None,
                );
            }
        },
        visit,
    )?;
    record_walk_trace(trace, &stats);
    Ok(DiscoveryStats {
        skipped_unreadable: stats.skipped_unreadable,
        cancelled: stats.cancelled,
    })
}

fn record_walk_trace(trace: Option<&CliTrace>, stats: &walk::WalkStats) {
    if let Some(trace) = trace {
        trace.record(
            Phase::DiscoveryEnumerate,
            0,
            stats.enumerate_elapsed,
            stats.visited_files,
        );
        trace.record(
            Phase::DiscoveryVisit,
            0,
            stats.visit_elapsed,
            stats.visited_files,
        );
        trace.record(
            Phase::DiscoveryOpenDirectoriesPeak,
            0,
            Duration::ZERO,
            stats.peak_open_directories,
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    key: OsString,
    path: PathBuf,
    display_path: String,
    highlight_ranges: Vec<Range<usize>>,
    match_annotation: Option<String>,
}

impl Candidate {
    #[cfg(test)]
    fn from_result(result: &SearchResult) -> Option<Self> {
        Self::from_result_with_details(result, false)
    }

    fn from_result_with_details(result: &SearchResult, show_details: bool) -> Option<Self> {
        let display_path = result.field_value(PATH_FIELD, 0)?.to_owned();
        Some(Self {
            key: result.item_id().key().to_owned(),
            path: PathBuf::from(result.item_id().key()),
            highlight_ranges: project_highlights(result, &display_path),
            match_annotation: if show_details {
                match_detail_annotation(result)
            } else {
                representation_match_annotation(result)
            },
            display_path,
        })
    }

    fn render_path(&self) -> String {
        let mut rendered = String::new();
        let mut end = 0;
        for range in &self.highlight_ranges {
            rendered.push_str(&escape_display_text(&self.display_path[end..range.start]));
            rendered.push_str(MATCH_STYLE);
            rendered.push_str(&escape_display_text(&self.display_path[range.clone()]));
            rendered.push_str(RESET_STYLE);
            end = range.end;
        }
        rendered.push_str(&escape_display_text(&self.display_path[end..]));
        if let Some(annotation) = &self.match_annotation {
            rendered.push(' ');
            rendered.push_str(DIM_STYLE);
            rendered.push_str(&escape_display_text(annotation));
            rendered.push_str(RESET_STYLE);
        }
        rendered
    }
}

fn representation_match_annotation(result: &SearchResult) -> Option<String> {
    let (label, evidence) = result.evidence().iter().find_map(|evidence| {
        let label = match evidence.representation_kind()? {
            RepresentationKind::Alias => "alias",
            RepresentationKind::GeneratedReadingKana
            | RepresentationKind::GeneratedReadingRomaji => "generated reading",
            _ => return None,
        };
        Some((label, evidence))
    })?;
    let provider = evidence.provider()?;
    let confidence = format_confidence(evidence.representation_confidence()?.basis_points());
    Some(format!("[{label}: {} {confidence}]", provider.name()))
}

fn match_detail_annotation(result: &SearchResult) -> Option<String> {
    let details = result
        .evidence()
        .iter()
        .map(|evidence| {
            let evidence_reasons = evidence.reasons();
            let reasons = evidence_reasons
                .iter()
                .filter(|reason| {
                    evidence_reasons.len() == 1 || **reason != TransformationReason::Literal
                })
                .map(|reason| transformation_reason_label(*reason))
                .collect::<Vec<_>>()
                .join(",");
            let mut detail = format!(
                "{}={}/{}",
                evidence.field_id(),
                match_quality_label(evidence.quality()),
                reasons
            );
            if let (Some(provider), Some(confidence)) =
                (evidence.provider(), evidence.representation_confidence())
            {
                detail.push_str(" via ");
                detail.push_str(provider.name());
                detail.push(' ');
                detail.push_str(&format_confidence(confidence.basis_points()));
            }
            detail
        })
        .collect::<Vec<_>>();
    (!details.is_empty()).then(|| format!("[match: {}]", details.join("; ")))
}

// Keep the arithmetic form until the project declares a Rust version that
// guarantees the integer `is_multiple_of` API.
#[allow(clippy::manual_is_multiple_of)]
fn format_confidence(basis_points: u16) -> String {
    if basis_points % 100 == 0 {
        format!("{}%", basis_points / 100)
    } else {
        format!("{}.{:02}%", basis_points / 100, basis_points % 100)
    }
}

fn match_quality_label(quality: MatchQuality) -> &'static str {
    match quality {
        MatchQuality::OriginalExact => "original exact",
        MatchQuality::NormalizedExact => "normalized exact",
        MatchQuality::ReadingExact => "reading exact",
        MatchQuality::AliasExact => "alias exact",
        MatchQuality::GeneratedReading => "generated reading",
        MatchQuality::MixedReading => "mixed reading",
        MatchQuality::Word => "word",
        MatchQuality::Prefix => "prefix",
        MatchQuality::Contiguous => "contiguous",
        MatchQuality::Subsequence => "subsequence",
        MatchQuality::Corrected => "corrected",
        _ => "other",
    }
}

fn transformation_reason_label(reason: TransformationReason) -> &'static str {
    match reason {
        TransformationReason::Literal => "literal",
        TransformationReason::Kana => "kana",
        TransformationReason::Prediction => "prediction",
        TransformationReason::LongVowel => "long vowel",
        TransformationReason::Sokuon => "sokuon",
        TransformationReason::SmallKana => "small kana",
        TransformationReason::DictionaryExact => "dictionary exact",
        TransformationReason::DictionaryPrefix => "dictionary prefix",
        TransformationReason::Reading => "reading",
        TransformationReason::GeneratedReading => "generated reading",
        TransformationReason::Alias => "alias",
        TransformationReason::Typing => "typing",
        TransformationReason::ConsonantAbbreviation => "consonant abbreviation",
        TransformationReason::Typo => "typo",
        _ => "other",
    }
}

fn project_highlights(result: &SearchResult, display_path: &str) -> Vec<Range<usize>> {
    let file_start = display_path
        .rfind(std::path::MAIN_SEPARATOR)
        .map_or(0, |offset| offset + std::path::MAIN_SEPARATOR.len_utf8());
    let file_name = &display_path[file_start..];
    let parent_end = file_start.checked_sub(std::path::MAIN_SEPARATOR.len_utf8());
    let parent_range = parent_end.map(|end| {
        let start = display_path[..end]
            .rfind(std::path::MAIN_SEPARATOR)
            .map_or(0, |offset| offset + std::path::MAIN_SEPARATOR.len_utf8());
        start..end
    });
    let mut ranges = Vec::new();

    for highlight in result.highlights() {
        let field = highlight.field_id().as_str();
        let Some(source) = result.field_value(field, highlight.value_index()) else {
            continue;
        };
        let offset = match field {
            PATH_FIELD if source == display_path => Some(0),
            NAME_FIELD if source == file_name => Some(file_start),
            PARENT_FIELD
                if parent_range
                    .as_ref()
                    .and_then(|range| display_path.get(range.clone()))
                    == Some(source) =>
            {
                parent_range.as_ref().map(|range| range.start)
            }
            STEM_FIELD
                if source == file_name
                    || file_name
                        .strip_prefix(source)
                        .is_some_and(|suffix| suffix.starts_with('.')) =>
            {
                Some(file_start)
            }
            EXTENSION_FIELD
                if file_name
                    .strip_suffix(source)
                    .is_some_and(|prefix| !prefix.is_empty() && prefix.ends_with('.')) =>
            {
                Some(file_start + file_name.len() - source.len())
            }
            _ => None,
        };
        let Some(offset) = offset else {
            continue;
        };
        let original = highlight.byte_range();
        if original.start >= original.end
            || !source.is_char_boundary(original.start)
            || !source.is_char_boundary(original.end)
            || original.end > source.len()
        {
            continue;
        }
        let Some(start) = offset.checked_add(original.start) else {
            continue;
        };
        let Some(end) = offset.checked_add(original.end) else {
            continue;
        };
        if display_path.get(start..end) != source.get(original.clone()) {
            continue;
        }
        ranges.push(start..end);
    }

    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged = Vec::<Range<usize>>::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SearchStatus {
    Searching,
    Partial { evaluated: usize, remaining: usize },
    Complete,
    Failed(String),
}

#[derive(Debug, Clone)]
struct SearchView {
    query: String,
    candidates: Vec<Candidate>,
    selected: usize,
    known_items: usize,
    matched_items: usize,
    reading_pending: usize,
    limited: bool,
    status: SearchStatus,
}

impl SearchView {
    fn searching(query: String, known_items: usize) -> Self {
        Self {
            query,
            candidates: Vec::new(),
            selected: 0,
            known_items,
            matched_items: 0,
            reading_pending: 0,
            limited: false,
            status: SearchStatus::Searching,
        }
    }
}

#[derive(Debug, Clone)]
struct SearchRequest {
    generation: u64,
    query: String,
}

#[derive(Debug, Clone)]
struct LimitRequest {
    search: SearchRequest,
    limit: NonZeroUsize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiscoveryStatus {
    Scanning,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadingStatus {
    Initializing,
    Active,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadingView {
    unadmitted: usize,
    ticket_bytes_lower_bound: usize,
    peak_ticket_bytes_lower_bound: usize,
    registered_total: usize,
    terminal_total: usize,
    retry_waiting: usize,
    active_tickets: HashMap<ItemRevision, ReadingTicketStage>,
    peak_active_tickets: usize,
    outcomes: ReadingOutcomeCounts,
    selection: reading::ReadingSelectionDiagnostics,
    status: ReadingStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReadingOutcomeCounts {
    added: usize,
    unknown: usize,
    stale: usize,
    ineligible: usize,
    limited: usize,
    registration_rejected: usize,
    provider_failed: usize,
    cancelled: usize,
    retry_pending: usize,
    invalid_outcome: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadingTicketStage {
    Unadmitted,
    Queued,
    RetryPending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscoveryView {
    indexed: usize,
    skipped_unreadable: usize,
    status: DiscoveryStatus,
}

#[derive(Debug)]
struct SharedState {
    generation: u64,
    last_input: Option<String>,
    request: Option<SearchRequest>,
    limit_request: Option<LimitRequest>,
    result_limit: usize,
    view: SearchView,
    selected_key: Option<OsString>,
    discovery: DiscoveryView,
    reading: ReadingView,
    reading_cancellation: Option<EnrichmentCancellation>,
    stopped: bool,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<SharedState>,
    wake: SearchWake,
    trace: Option<Arc<CliTrace>>,
    show_match_details: bool,
    #[cfg(test)]
    search_loop_iterations: AtomicU64,
}

#[derive(Debug)]
struct SearchWake {
    condvar: Condvar,
    epoch: AtomicU64,
}

impl SearchWake {
    fn new() -> Self {
        Self {
            condvar: Condvar::new(),
            epoch: AtomicU64::new(0),
        }
    }

    fn notify_all(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.condvar.notify_all();
    }
}

impl Shared {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_trace(None)
    }

    #[cfg(test)]
    fn new_with_trace(trace: Option<Arc<CliTrace>>) -> Self {
        Self::new_with_options(trace, false)
    }

    fn new_with_options(trace: Option<Arc<CliTrace>>, show_match_details: bool) -> Self {
        Self {
            state: Mutex::new(SharedState {
                generation: 0,
                last_input: None,
                request: None,
                limit_request: None,
                result_limit: INITIAL_RESULT_LIMIT,
                view: SearchView::searching(String::new(), 0),
                selected_key: None,
                discovery: DiscoveryView {
                    indexed: 0,
                    skipped_unreadable: 0,
                    status: DiscoveryStatus::Scanning,
                },
                reading: ReadingView {
                    unadmitted: 0,
                    ticket_bytes_lower_bound: 0,
                    peak_ticket_bytes_lower_bound: 0,
                    registered_total: 0,
                    terminal_total: 0,
                    retry_waiting: 0,
                    active_tickets: HashMap::new(),
                    peak_active_tickets: 0,
                    outcomes: ReadingOutcomeCounts::default(),
                    selection: reading::ReadingSelectionDiagnostics::default(),
                    status: ReadingStatus::Initializing,
                },
                reading_cancellation: None,
                stopped: false,
            }),
            wake: SearchWake::new(),
            trace,
            show_match_details,
            #[cfg(test)]
            search_loop_iterations: AtomicU64::new(0),
        }
    }

    fn record(&self, phase: Phase, generation: u64, duration: Duration, count: usize) {
        if let Some(trace) = &self.trace {
            trace.record(phase, generation, duration, count);
        }
    }

    fn record_terminal(&self, phase: Phase, generation: u64, duration: Duration, count: usize) {
        if let Some(trace) = &self.trace {
            trace.record_terminal(phase, generation, duration, count);
        }
    }

    fn record_current(&self, phase: Phase, duration: Duration, count: usize) {
        if let Some(trace) = &self.trace {
            trace.record(phase, self.lock().generation, duration, count);
        }
    }

    fn lock(&self) -> MutexGuard<'_, SharedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn observe_input(&self, input: &str) {
        let mut state = self.lock();
        if state.last_input.as_deref() == Some(input) {
            return;
        }
        state.generation = state.generation.saturating_add(1);
        state.last_input = Some(input.to_owned());
        if let Some(candidate) = state.view.candidates.get(state.view.selected) {
            state.selected_key = Some(candidate.key.clone());
        }
        let request = SearchRequest {
            generation: state.generation,
            query: input.to_owned(),
        };
        state.view = SearchView::searching(request.query.clone(), state.view.known_items);
        state.request = Some(request);
        state.limit_request = None;
        self.wake.notify_all();
        let generation = state.generation;
        drop(state);
        self.record(
            Phase::Input,
            generation,
            Duration::ZERO,
            input.chars().count(),
        );
    }

    fn take_request(&self) -> Option<SearchRequest> {
        self.lock().request.take()
    }

    fn take_limit_request(&self) -> Option<LimitRequest> {
        self.lock().limit_request.take()
    }

    fn request_more(state: &mut SharedState) {
        let shown = state.view.candidates.len();
        if shown == 0 || state.view.matched_items <= shown {
            return;
        }
        let next = state
            .result_limit
            .saturating_add(DISPLAY_LIMIT)
            .min(state.view.matched_items);
        if next <= state.result_limit {
            return;
        }
        state.result_limit = next;
        state.limit_request = Some(LimitRequest {
            search: SearchRequest {
                generation: state.generation,
                query: state.view.query.clone(),
            },
            limit: NonZeroUsize::new(next).expect("shown candidates make next non-zero"),
        });
    }

    fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    fn register_reading_cancellation(&self, cancellation: EnrichmentCancellation) {
        let mut state = self.lock();
        if state.stopped {
            cancellation.cancel();
        } else {
            state.reading_cancellation = Some(cancellation);
        }
    }

    fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        if let Some(cancellation) = state.reading_cancellation.take() {
            cancellation.cancel();
        }
        self.wake.notify_all();
    }

    fn notify_snapshot(&self) {
        let _state = self.lock();
        self.wake.notify_all();
    }

    fn wait_for_work(&self, wake_epoch: u64, timeout: Option<Duration>) {
        let state = self.lock();
        if state.stopped
            || state.request.is_some()
            || state.limit_request.is_some()
            || self.wake.epoch.load(Ordering::Acquire) != wake_epoch
        {
            return;
        }
        if let Some(timeout) = timeout {
            let _ = self
                .wake
                .condvar
                .wait_timeout(state, timeout)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        } else {
            drop(
                self.wake
                    .condvar
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
        }
    }

    fn publish_snapshot(&self, request: &SearchRequest, snapshot: &Snapshot) -> bool {
        let candidates = snapshot
            .results()
            .iter()
            .filter_map(|result| {
                Candidate::from_result_with_details(result, self.show_match_details)
            })
            .collect::<Vec<_>>();
        let target_rank = self.trace.as_ref().and_then(|trace| {
            candidates
                .iter()
                .position(|candidate| trace.is_target_key(&candidate.key))
        });
        let reading_pending = snapshot
            .representation_states()
            .iter()
            .filter_map(|(_, state)| match state {
                RepresentationState::Building { pending, .. } => Some(*pending),
                _ => None,
            })
            .sum();
        let mut state = self.lock();
        if state.generation != request.generation
            || state.last_input.as_deref() != Some(&request.query)
        {
            return false;
        }

        let selected = state
            .selected_key
            .as_ref()
            .and_then(|key| {
                candidates
                    .iter()
                    .position(|candidate| &candidate.key == key)
            })
            .unwrap_or(0);
        state.view = SearchView {
            query: request.query.clone(),
            candidates,
            selected,
            known_items: snapshot.known_items(),
            matched_items: snapshot.matched_items(),
            reading_pending,
            limited: !snapshot.limitations().is_empty(),
            status: match snapshot.coverage() {
                Coverage::Complete => SearchStatus::Complete,
                Coverage::Partial { remaining } => SearchStatus::Partial {
                    evaluated: snapshot.evaluated_items(),
                    remaining,
                },
            },
        };
        if state.selected_key.is_some()
            && state.view.selected + DISPLAY_LIMIT / 2 >= state.view.candidates.len()
        {
            Self::request_more(&mut state);
        }
        self.wake.notify_all();
        drop(state);
        if let (Some(trace), Some(rank)) = (&self.trace, target_rank) {
            trace.record_target(
                TargetPhase::SnapshotPublished,
                request.generation,
                Duration::ZERO,
                1,
                Some(snapshot.store_revision().get()),
                Some(rank),
            );
        }
        for (phase, count) in [
            (Phase::SnapshotKnown, snapshot.known_items()),
            (Phase::SnapshotEvaluated, snapshot.evaluated_items()),
            (Phase::SnapshotMatched, snapshot.matched_items()),
            (Phase::ReadingPending, reading_pending),
        ] {
            self.record(phase, request.generation, Duration::ZERO, count);
        }
        true
    }

    fn publish_error(&self, request: &SearchRequest, error: String) -> bool {
        let mut state = self.lock();
        if state.generation != request.generation
            || state.last_input.as_deref() != Some(&request.query)
        {
            return false;
        }
        state.view.candidates.clear();
        state.view.selected = 0;
        state.view.status = SearchStatus::Failed(error);
        self.wake.notify_all();
        true
    }

    fn publish_discovery_progress(&self, indexed: usize) {
        let mut state = self.lock();
        state.discovery.indexed = indexed;
        state.view.known_items = state.view.known_items.max(indexed);
        self.wake.notify_all();
    }

    fn publish_discovery_ready(&self, indexed: usize, stats: DiscoveryStats) {
        let mut state = self.lock();
        state.discovery = DiscoveryView {
            indexed,
            skipped_unreadable: stats.skipped_unreadable,
            status: DiscoveryStatus::Ready,
        };
        state.view.known_items = state.view.known_items.max(indexed);
        self.wake.notify_all();
    }

    fn publish_discovery_error(&self, error: String) {
        let mut state = self.lock();
        state.discovery.status = DiscoveryStatus::Failed(error);
        self.wake.notify_all();
    }

    fn discovery_is_terminal(&self) -> bool {
        matches!(
            self.lock().discovery.status,
            DiscoveryStatus::Ready | DiscoveryStatus::Failed(_)
        )
    }

    fn reading_is_terminal(&self) -> bool {
        matches!(
            self.lock().reading.status,
            ReadingStatus::Ready | ReadingStatus::Failed(_)
        )
    }

    fn readings_failed(&self) -> bool {
        matches!(self.lock().reading.status, ReadingStatus::Failed(_))
    }

    fn publish_reading_registered(&self, tickets: &[ReadingTicket], ticket_bytes: usize) {
        let mut state = self.lock();
        for ticket in tickets {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                state.reading.active_tickets.entry(ticket.revision)
            {
                entry.insert(ReadingTicketStage::Unadmitted);
            } else {
                state.reading.outcomes.invalid_outcome += 1;
                if !matches!(state.reading.status, ReadingStatus::Failed(_)) {
                    state.reading.status = ReadingStatus::Failed(format!(
                        "duplicate Japanese reading ticket revision {}",
                        ticket.revision.get()
                    ));
                }
            }
        }
        state.reading.peak_active_tickets = state
            .reading
            .peak_active_tickets
            .max(state.reading.active_tickets.len());
        state.reading.unadmitted = state.reading.unadmitted.saturating_add(tickets.len());
        state.reading.registered_total =
            state.reading.registered_total.saturating_add(tickets.len());
        state.reading.ticket_bytes_lower_bound = state
            .reading
            .ticket_bytes_lower_bound
            .saturating_add(ticket_bytes);
        state.reading.peak_ticket_bytes_lower_bound = state
            .reading
            .peak_ticket_bytes_lower_bound
            .max(state.reading.ticket_bytes_lower_bound);
        self.wake.notify_all();
    }

    fn publish_reading_outcome(
        &self,
        id: &ItemId,
        revision: ItemRevision,
        outcome: EnrichmentOutcome,
        store_revision: Option<u64>,
    ) {
        let mut state = self.lock();
        let Some(stage) = state.reading.active_tickets.remove(&revision) else {
            state.reading.outcomes.invalid_outcome += 1;
            if !matches!(state.reading.status, ReadingStatus::Failed(_)) {
                state.reading.status = ReadingStatus::Failed(format!(
                    "unexpected Japanese reading outcome for revision {}",
                    revision.get()
                ));
            }
            self.wake.notify_all();
            return;
        };
        if stage == ReadingTicketStage::RetryPending {
            state.reading.retry_waiting = state.reading.retry_waiting.saturating_sub(1);
        }
        state.reading.terminal_total = state.reading.terminal_total.saturating_add(1);
        let target_phase = match outcome {
            EnrichmentOutcome::Added => {
                state.reading.outcomes.added += 1;
                TargetPhase::ReadingAdded
            }
            EnrichmentOutcome::UnknownReading => {
                state.reading.outcomes.unknown += 1;
                TargetPhase::ReadingUnknown
            }
            EnrichmentOutcome::Stale => {
                state.reading.outcomes.stale += 1;
                TargetPhase::ReadingStale
            }
            EnrichmentOutcome::Limited => {
                state.reading.outcomes.limited += 1;
                TargetPhase::ReadingLimited
            }
            EnrichmentOutcome::RegistrationRejected => {
                state.reading.outcomes.registration_rejected += 1;
                TargetPhase::ReadingRegistrationRejected
            }
            EnrichmentOutcome::ProviderFailed => {
                state.reading.outcomes.provider_failed += 1;
                TargetPhase::ReadingProviderFailed
            }
            EnrichmentOutcome::Cancelled => {
                state.reading.outcomes.cancelled += 1;
                TargetPhase::ReadingCancelled
            }
        };
        self.wake.notify_all();
        drop(state);
        if let Some(trace) = &self.trace
            && trace.is_target_key(id.key())
        {
            trace.record_target(target_phase, 0, Duration::ZERO, 1, store_revision, None);
        }
    }

    fn publish_reading_ineligible(&self, count: usize) {
        let mut state = self.lock();
        state.reading.outcomes.ineligible = state.reading.outcomes.ineligible.saturating_add(count);
    }

    fn publish_reading_retry_pending(&self, id: &ItemId, revision: ItemRevision) {
        let mut state = self.lock();
        match state.reading.active_tickets.get_mut(&revision) {
            Some(stage) if *stage != ReadingTicketStage::RetryPending => {
                *stage = ReadingTicketStage::RetryPending;
            }
            _ => {
                state.reading.outcomes.invalid_outcome += 1;
                if !matches!(state.reading.status, ReadingStatus::Failed(_)) {
                    state.reading.status = ReadingStatus::Failed(format!(
                        "unexpected Japanese reading retry for revision {}",
                        revision.get()
                    ));
                }
                self.wake.notify_all();
                return;
            }
        }
        state.reading.retry_waiting = state.reading.retry_waiting.saturating_add(1);
        state.reading.outcomes.retry_pending =
            state.reading.outcomes.retry_pending.saturating_add(1);
        self.wake.notify_all();
        drop(state);
        if let Some(trace) = &self.trace
            && trace.is_target_key(id.key())
        {
            trace.record_target(
                TargetPhase::ReadingRetryPending,
                0,
                Duration::ZERO,
                1,
                None,
                None,
            );
        }
    }

    fn publish_reading_retry_resolved(&self, revision: ItemRevision) {
        let mut state = self.lock();
        if let Some(stage) = state.reading.active_tickets.get_mut(&revision)
            && *stage == ReadingTicketStage::RetryPending
        {
            *stage = ReadingTicketStage::Unadmitted;
            state.reading.retry_waiting = state.reading.retry_waiting.saturating_sub(1);
        }
        self.wake.notify_all();
    }

    fn publish_reading_queued(&self, revision: ItemRevision) {
        let mut state = self.lock();
        if let Some(stage) = state.reading.active_tickets.get_mut(&revision) {
            *stage = ReadingTicketStage::Queued;
        }
        self.wake.notify_all();
    }

    fn record_reading_outcome_summary(&self) {
        let state = self.lock();
        let outcomes = state.reading.outcomes.clone();
        let unresolved = state.reading.active_tickets.len();
        let ledger_peak_bytes = state
            .reading
            .peak_active_tickets
            .saturating_mul(std::mem::size_of::<(ItemRevision, ReadingTicketStage)>());
        drop(state);
        for (phase, count) in [
            (Phase::ReadingTicketAdded, outcomes.added),
            (Phase::ReadingTicketUnknown, outcomes.unknown),
            (Phase::ReadingTicketStale, outcomes.stale),
            (Phase::ReadingTicketIneligible, outcomes.ineligible),
            (Phase::ReadingTicketLimited, outcomes.limited),
            (
                Phase::ReadingTicketRegistrationRejected,
                outcomes.registration_rejected,
            ),
            (Phase::ReadingTicketProviderFailed, outcomes.provider_failed),
            (Phase::ReadingTicketCancelled, outcomes.cancelled),
            (Phase::ReadingTicketRetryPending, outcomes.retry_pending),
            (Phase::ReadingTicketUnresolved, unresolved),
            (Phase::ReadingTicketInvalidOutcome, outcomes.invalid_outcome),
            (Phase::ReadingTicketLedgerPeakBytes, ledger_peak_bytes),
        ] {
            self.record_terminal(phase, 0, Duration::ZERO, count);
        }
    }

    fn publish_reading_ticket_consumed(&self, count: usize, ticket_bytes: usize) {
        let mut state = self.lock();
        state.reading.unadmitted = state.reading.unadmitted.saturating_sub(count);
        state.reading.ticket_bytes_lower_bound = state
            .reading
            .ticket_bytes_lower_bound
            .saturating_sub(ticket_bytes);
        self.wake.notify_all();
    }

    fn reading_ticket_bytes(&self) -> usize {
        self.lock().reading.ticket_bytes_lower_bound
    }

    fn peak_reading_ticket_bytes(&self) -> usize {
        self.lock().reading.peak_ticket_bytes_lower_bound
    }

    fn publish_reading_active(&self) {
        let mut state = self.lock();
        state.reading.status = ReadingStatus::Active;
        self.wake.notify_all();
    }

    fn publish_reading_selection(&self, selection: reading::ReadingSelectionDiagnostics) {
        let mut state = self.lock();
        state.reading.selection = selection;
        self.wake.notify_all();
    }

    fn publish_reading_ready(&self) -> Result<(), String> {
        let mut state = self.lock();
        if let ReadingStatus::Failed(error) = &state.reading.status {
            return Err(error.clone());
        }
        if state.reading.unadmitted != 0
            || state.reading.retry_waiting != 0
            || !state.reading.active_tickets.is_empty()
            || state.reading.terminal_total != state.reading.registered_total
        {
            return Err(format!(
                "Japanese reading tickets stopped without a terminal outcome ({}/{} accounted, {} active, {} unadmitted, {} retrying)",
                state.reading.terminal_total,
                state.reading.registered_total,
                state.reading.active_tickets.len(),
                state.reading.unadmitted,
                state.reading.retry_waiting,
            ));
        }
        state.reading.status = ReadingStatus::Ready;
        self.wake.notify_all();
        Ok(())
    }

    fn publish_reading_error(&self, error: String) {
        let mut state = self.lock();
        state.reading.status = ReadingStatus::Failed(error);
        state.reading.unadmitted = 0;
        state.reading.ticket_bytes_lower_bound = 0;
        self.wake.notify_all();
    }

    fn move_selection(&self, input: &str, direction: Direction) {
        let mut state = self.lock();
        if state.view.query != input || state.view.candidates.is_empty() {
            return;
        }
        state.view.selected = match direction {
            Direction::Previous => state.view.selected.saturating_sub(1),
            Direction::Next => (state.view.selected + 1).min(state.view.candidates.len() - 1),
        };
        state.selected_key = state
            .view
            .candidates
            .get(state.view.selected)
            .map(|candidate| candidate.key.clone());
        if matches!(direction, Direction::Next)
            && state.view.selected + DISPLAY_LIMIT / 2 >= state.view.candidates.len()
        {
            Self::request_more(&mut state);
            self.wake.notify_all();
        }
    }

    fn selected_path(&self, input: &str) -> Option<PathBuf> {
        let state = self.lock();
        if state.view.query != input || matches!(state.view.status, SearchStatus::Searching) {
            return None;
        }
        let candidate = state.view.candidates.get(state.view.selected)?;
        if state
            .selected_key
            .as_ref()
            .is_some_and(|key| &candidate.key != key)
        {
            return None;
        }
        Some(candidate.path.clone())
    }

    fn render(&self, input: &str) -> String {
        let state = self.lock();
        if state.view.query != input {
            return "\n  searching… · scanning…".to_owned();
        }

        let mut output = String::new();
        output.push('\n');
        let known_items = state.view.known_items.max(state.discovery.indexed);
        match &state.view.status {
            SearchStatus::Searching => {
                output.push_str(&format!("  searching {known_items} files…"));
            }
            SearchStatus::Partial {
                evaluated,
                remaining,
            } => {
                output.push_str(&format!(
                    "  {} matches · {evaluated}/{} checked · {remaining} remaining",
                    state.view.matched_items, known_items
                ));
            }
            SearchStatus::Complete => {
                output.push_str(&format!(
                    "  {} matches · {} files",
                    state.view.matched_items, known_items
                ));
            }
            SearchStatus::Failed(error) => output.push_str(&format!("  search error: {error}")),
        }
        if state.view.limited {
            output.push_str(" · limited");
        }
        if state.view.matched_items > state.view.candidates.len() {
            output.push_str(&format!(" · {} shown", state.view.candidates.len()));
        }
        let reading_pending = state
            .view
            .reading_pending
            .saturating_add(state.reading.unadmitted);
        match &state.reading.status {
            ReadingStatus::Initializing => output.push_str(" · readings initializing…"),
            ReadingStatus::Active if reading_pending > 0 => {
                output.push_str(&format!(" · {reading_pending} readings…"));
            }
            ReadingStatus::Failed(error) => {
                output.push_str(&format!(" · reading error: {}", escape_display_text(error)));
            }
            ReadingStatus::Active | ReadingStatus::Ready => {}
        }
        let selection = state.reading.selection;
        if matches!(&state.reading.status, ReadingStatus::Ready)
            && (selection.field_regions_limited > 0
                || selection.han_windows_omitted > 0
                || selection.oversize_graphemes_omitted > 0
                || selection.span_heavy_paths_skipped > 0)
        {
            output.push_str(&format!(
                " · readings limited: {} regions, {} paths omitted, {} windows skipped, {} oversized graphemes, {} dense paths skipped",
                selection.field_regions_limited,
                selection.representations_omitted,
                selection.han_windows_omitted,
                selection.oversize_graphemes_omitted,
                selection.span_heavy_paths_skipped,
            ));
        }
        match &state.discovery.status {
            DiscoveryStatus::Scanning => output.push_str(" · scanning…"),
            DiscoveryStatus::Ready => {}
            DiscoveryStatus::Failed(error) => {
                output.push_str(&format!(" · discovery error: {error}"));
            }
        }
        if state.discovery.skipped_unreadable > 0 {
            output.push_str(&format!(
                " · {} unreadable",
                state.discovery.skipped_unreadable
            ));
        }
        output.push_str("\n  ↑/↓ or C-p/C-n select · Enter accept · Esc cancel");

        let start = state
            .view
            .selected
            .saturating_sub(DISPLAY_LIMIT.saturating_sub(1));
        let selected_current = state.selected_key.as_ref().is_none_or(|key| {
            state
                .view
                .candidates
                .get(state.view.selected)
                .is_some_and(|candidate| &candidate.key == key)
        });
        let mut target_rendered = false;
        for (index, candidate) in state
            .view
            .candidates
            .iter()
            .enumerate()
            .skip(start)
            .take(DISPLAY_LIMIT)
        {
            output.push('\n');
            output.push_str(if index == state.view.selected && selected_current {
                "> "
            } else {
                "  "
            });
            output.push_str(&candidate.render_path());
            target_rendered |= self
                .trace
                .as_ref()
                .is_some_and(|trace| trace.is_target_key(&candidate.key));
        }
        let generation = state.generation;
        drop(state);
        if target_rendered && let Some(trace) = &self.trace {
            trace.record_target(
                TargetPhase::HintRendered,
                generation,
                Duration::ZERO,
                1,
                None,
                None,
            );
        }
        output
    }
}

fn escape_display_text(text: &str) -> String {
    let mut display = String::new();
    for ch in text.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            display.extend(ch.escape_default());
        } else {
            display.push(ch);
        }
    }
    display
}

struct ActiveSearch {
    request: SearchRequest,
    pending: Option<PendingQuery>,
    revision: Option<QueryRevision>,
    last_sequence: Option<u64>,
    target_last_visible_revision: Option<ItemRevision>,
    submitted_at: Instant,
}

struct FinderHint(String);

impl Hint for FinderHint {
    fn display(&self) -> &str {
        &self.0
    }

    fn completion(&self) -> Option<&str> {
        None
    }
}

struct FinderHelper {
    shared: Arc<Shared>,
}

impl Completer for FinderHelper {
    type Candidate = String;
}

impl Hinter for FinderHelper {
    type Hint = FinderHint;

    fn hint(
        &self,
        line: &str,
        _position: usize,
        _context: &rustyline::Context<'_>,
    ) -> Option<Self::Hint> {
        self.shared.observe_input(line);
        let started = Instant::now();
        let rendered = self.shared.render(line);
        self.shared
            .record_current(Phase::HintRender, started.elapsed(), rendered.len());
        Some(FinderHint(rendered))
    }
}

impl Highlighter for FinderHelper {
    fn highlight_hint<'hint>(&self, hint: &'hint str) -> Cow<'hint, str> {
        Cow::Borrowed(hint)
    }
}

impl Validator for FinderHelper {}
impl Helper for FinderHelper {}

#[derive(Debug, Clone, Copy)]
enum Direction {
    Previous,
    Next,
}

struct SelectHandler {
    shared: Arc<Shared>,
    direction: Direction,
}

impl ConditionalEventHandler for SelectHandler {
    fn handle(
        &self,
        _event: &Event,
        _repeat: RepeatCount,
        _positive: bool,
        context: &EventContext<'_>,
    ) -> Option<Cmd> {
        self.shared.move_selection(context.line(), self.direction);
        Some(Cmd::Repaint)
    }
}

struct AcceptHandler {
    shared: Arc<Shared>,
}

struct IgnoreHintCompletionHandler;

impl ConditionalEventHandler for IgnoreHintCompletionHandler {
    fn handle(
        &self,
        _event: &Event,
        _repeat: RepeatCount,
        _positive: bool,
        context: &EventContext<'_>,
    ) -> Option<Cmd> {
        (context.has_hint() && context.pos() == context.line().len()).then_some(Cmd::Noop)
    }
}

impl ConditionalEventHandler for AcceptHandler {
    fn handle(
        &self,
        _event: &Event,
        _repeat: RepeatCount,
        _positive: bool,
        context: &EventContext<'_>,
    ) -> Option<Cmd> {
        if self.shared.selected_path(context.line()).is_some() {
            Some(Cmd::AcceptLine)
        } else {
            Some(Cmd::Repaint)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kasane_engine::{
        Confidence, InterpretationKind, LiteralOnly, MatchQuality, OriginSpan, RepresentationKind,
        StaticExpander, TypoOperation,
    };
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn cli_reserves_parallelism_for_discovery_reading_and_repaint() {
        assert_eq!(
            cli_search_worker_count(NonZeroUsize::new(1).expect("one")),
            NonZeroUsize::new(1).expect("one")
        );
        for available in [2, 4, 8, 64] {
            assert_eq!(
                cli_search_worker_count(NonZeroUsize::new(available).expect("positive")),
                NonZeroUsize::new(2).expect("two")
            );
        }
    }

    #[derive(Clone)]
    struct HeldReadingProvider {
        identity: ProviderIdentity,
        release: Arc<(Mutex<bool>, Condvar)>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct RejectingReadingProvider(ProviderIdentity);

    impl RepresentationProvider for RejectingReadingProvider {
        fn identity(&self) -> &ProviderIdentity {
            &self.0
        }

        fn representations(
            &self,
            _candidate: CandidateText<'_>,
        ) -> Result<Vec<RepresentationInput>, RepresentationError> {
            Err(RepresentationError::ProviderFailure {
                provider: "rejecting-reading-fixture".to_owned(),
                message: "injected analysis failure".to_owned(),
            })
        }
    }

    impl RepresentationProvider for HeldReadingProvider {
        fn identity(&self) -> &ProviderIdentity {
            &self.identity
        }

        fn supports_field(&self, field: &kasane_engine::FieldId) -> bool {
            matches!(field.as_str(), STEM_FIELD | NAME_FIELD | PARENT_FIELD)
        }

        fn representations(
            &self,
            _candidate: CandidateText<'_>,
        ) -> Result<Vec<RepresentationInput>, RepresentationError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let (lock, signal) = &*self.release;
            let guard = lock.lock().expect("reading gate lock");
            let (released, _) = signal
                .wait_timeout_while(guard, Duration::from_secs(10), |released| !*released)
                .expect("reading gate wait");
            if !*released {
                return Err(RepresentationError::ProviderFailure {
                    provider: "held-reading-fixture".to_owned(),
                    message: "gate was not released".to_owned(),
                });
            }
            Ok(Vec::new())
        }
    }

    #[test]
    fn arguments_allow_optional_dictionary_only() {
        assert!(matches!(
            parse_args(Vec::<OsString>::new()),
            Ok(CliAction::Run(CliOptions { dictionary: None }))
        ));
        assert!(matches!(
            parse_args([OsString::from("--dictionary"), OsString::from("dict")]),
            Ok(CliAction::Run(CliOptions { dictionary: Some(path) })) if path == Path::new("dict")
        ));
        assert!(matches!(
            parse_args([OsString::from("--help")]),
            Ok(CliAction::Help)
        ));
        assert_eq!(
            parse_args([OsString::from("--dictionary")]).unwrap_err(),
            "--dictionary requires a path"
        );
        assert_eq!(
            parse_args([OsString::from("--query")]).unwrap_err(),
            "unknown argument `--query`; try --help"
        );
    }

    #[test]
    fn reading_ready_requires_every_registered_ticket_to_finish_and_retries_to_resolve() {
        let shared = Shared::new();
        let ticket_id = ItemId::new(SourceId::new("files"), "unknown");
        let ticket = ReadingTicket {
            id: ticket_id.clone(),
            revision: ItemRevision::default(),
            epoch: ProducerEpoch::default(),
            store_revision: 0,
        };
        shared.publish_reading_registered(&[ticket], 64);
        shared.publish_reading_ticket_consumed(1, 64);
        assert!(shared.publish_reading_ready().is_err());
        shared.publish_reading_retry_pending(&ticket_id, ItemRevision::default());
        assert!(shared.publish_reading_ready().is_err());
        shared.publish_reading_retry_resolved(ItemRevision::default());
        shared.publish_reading_queued(ItemRevision::default());
        shared.publish_reading_outcome(
            &ticket_id,
            ItemRevision::default(),
            EnrichmentOutcome::UnknownReading,
            None,
        );
        shared.publish_reading_ineligible(2);
        shared
            .publish_reading_ready()
            .expect("all tickets terminal");
        let state = shared.lock();
        assert_eq!(state.reading.outcomes.unknown, 1);
        assert_eq!(state.reading.outcomes.ineligible, 2);
        assert_eq!(state.reading.outcomes.retry_pending, 1);
        assert_eq!(state.reading.status, ReadingStatus::Ready);
    }

    #[test]
    fn duplicate_reading_outcome_is_rejected() {
        let shared = Shared::new();
        let ticket_id = ItemId::new(SourceId::new("files"), "unknown");
        let ticket = ReadingTicket {
            id: ticket_id.clone(),
            revision: ItemRevision::default(),
            epoch: ProducerEpoch::default(),
            store_revision: 0,
        };
        shared.publish_reading_registered(&[ticket], 64);
        shared.publish_reading_ticket_consumed(1, 64);
        shared.publish_reading_outcome(
            &ticket_id,
            ItemRevision::default(),
            EnrichmentOutcome::UnknownReading,
            None,
        );
        shared.publish_reading_outcome(
            &ticket_id,
            ItemRevision::default(),
            EnrichmentOutcome::UnknownReading,
            None,
        );
        assert!(shared.publish_reading_ready().is_err());
        let state = shared.lock();
        assert_eq!(state.reading.terminal_total, 1);
        assert_eq!(state.reading.outcomes.invalid_outcome, 1);
        assert!(matches!(state.reading.status, ReadingStatus::Failed(_)));
    }

    #[test]
    fn a_prior_reading_failure_cannot_be_overwritten_by_a_ready_report() {
        let shared = Shared::new();
        shared.publish_reading_error("provider failed".to_owned());
        assert!(shared.publish_reading_ready().is_err());
        assert_eq!(
            shared.lock().reading.status,
            ReadingStatus::Failed("provider failed".to_owned())
        );
    }

    #[test]
    fn target_trace_keys_use_the_same_root_relative_os_name_as_discovery() {
        let root = Path::new("/tmp/kasane-target-root");
        let key = Path::new("sub/目的.txt");
        assert_eq!(
            normalize_trace_target_key(root, key).expect("relative target"),
            key.as_os_str()
        );
        assert_eq!(
            normalize_trace_target_key(root, &root.join(key)).expect("absolute target"),
            key.as_os_str()
        );
        assert!(normalize_trace_target_key(root, Path::new("../outside.txt")).is_err());
        assert!(normalize_trace_target_key(root, Path::new("/tmp/elsewhere.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn target_trace_key_preserves_a_non_utf8_file_name() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(b"non-utf8-\xff".to_vec());
        assert_eq!(
            normalize_trace_target_key(Path::new("/tmp/root"), Path::new(&raw))
                .expect("OS-native target key"),
            raw
        );
    }

    #[test]
    fn missing_dictionary_is_an_error_instead_of_literal_fallback() {
        let missing = env::temp_dir().join("kasane-cli-dictionary-that-does-not-exist");
        let error = load_expander(Some(&missing)).expect_err("missing dictionary must fail");
        assert!(error.contains("cannot load dictionary"));
        assert!(error.contains("kasane-cli-dictionary-that-does-not-exist"));
    }

    #[test]
    fn migemo_expansion_starts_at_three_unicode_scalars() {
        assert!(!should_expand_migemo(""));
        assert!(!should_expand_migemo("t"));
        assert!(!should_expand_migemo("tu"));
        assert!(should_expand_migemo("tui"));
        assert!(should_expand_migemo("あいう"));
    }

    #[test]
    fn cli_expander_forwards_shared_mixed_rule_paths_without_complete_enumeration() {
        let table = kasane_engine::RomajiTableBuilder::empty()
            .add("x", ["あ", "い"])
            .build()
            .expect("ambiguous rule");
        let expander = CliExpander::RomanKana(RomanKanaExpander::with_table(table));
        let program = kasane_engine::QueryCompiler::new(expander)
            .limits(kasane_engine::QueryLimits {
                max_expansions_per_term: 1,
                ..kasane_engine::QueryLimits::default()
            })
            .compile_single("xxxxxxx今xxxxxxx")
            .expect("CLI wrapper must use shared mixed paths");
        assert_eq!(program.term_count(), 1);
    }

    #[test]
    fn discovery_is_terminal_only_after_scanning_finishes() {
        let shared = Shared::new();
        assert!(!shared.discovery_is_terminal());

        shared.publish_discovery_ready(0, DiscoveryStats::default());
        assert!(shared.discovery_is_terminal());

        shared.publish_discovery_error("refresh failed".to_owned());
        assert!(shared.discovery_is_terminal());
    }

    #[test]
    fn file_collection_excludes_generated_directories_and_symlinks() {
        let root = temporary_directory("collect");
        fs::create_dir_all(root.join("src")).expect("src directory");
        fs::create_dir_all(root.join(".git")).expect("git directory");
        fs::create_dir_all(root.join("target")).expect("target directory");
        fs::write(root.join("README.md"), "readme").expect("README");
        fs::write(root.join("src/main.rs"), "fn main() {}").expect("source");
        fs::write(root.join(".git/config"), "git").expect("git file");
        fs::write(root.join("target/output"), "target").expect("target file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("src"), root.join("linked-src"))
            .expect("directory symlink");

        let mut paths = Vec::new();
        let stats = walk_files(
            &root,
            || false,
            |path| {
                paths.push(path);
                true
            },
            None,
        )
        .expect("walk files");
        paths.sort_unstable();
        assert_eq!(
            paths,
            [PathBuf::from("README.md"), PathBuf::from("src/main.rs")]
        );
        assert_eq!(stats, DiscoveryStats::default());
        fs::remove_dir_all(&root).expect("remove temporary directory");
    }

    #[test]
    fn file_walk_visits_sibling_directories_before_descending_further() {
        let root = temporary_directory("breadth-first-walk");
        for sibling in ["first", "second"] {
            let directory = root.join(sibling);
            fs::create_dir_all(directory.join("nested")).expect("nested directory");
            fs::write(directory.join("near.txt"), "near").expect("near file");
            fs::write(directory.join("nested/deep.txt"), "deep").expect("deep file");
        }

        let mut paths = Vec::new();
        walk_files(
            &root,
            || false,
            |path| {
                paths.push(path);
                true
            },
            None,
        )
        .expect("walk files");

        let position = |expected: &str| {
            paths
                .iter()
                .position(|path| path == Path::new(expected))
                .unwrap_or_else(|| panic!("missing {expected:?} in {paths:?}"))
        };
        let last_near = position("first/near.txt").max(position("second/near.txt"));
        let first_deep = position("first/nested/deep.txt").min(position("second/nested/deep.txt"));
        assert!(
            last_near < first_deep,
            "all files in sibling directories must be visited before deeper files: {paths:?}"
        );

        fs::remove_dir_all(&root).expect("remove temporary directory");
    }

    #[test]
    fn file_walk_can_stop_before_enumeration_finishes() {
        let root = temporary_directory("stop-walk");
        fs::write(root.join("a"), "a").expect("first file");
        fs::write(root.join("b"), "b").expect("second file");
        let mut paths = Vec::new();

        let stats = walk_files(
            &root,
            || false,
            |path| {
                paths.push(path);
                false
            },
            None,
        )
        .expect("walk files");

        assert_eq!(paths.len(), 1);
        assert!(stats.cancelled);
        fs::remove_dir_all(&root).expect("remove temporary directory");
    }

    #[test]
    fn file_fields_rank_a_dense_stem_before_an_accidental_path_subsequence() {
        let expander = StaticExpander::new().with("tamitti", "たみっち", InterpretationKind::Kana);
        let engine = Engine::new(cli_engine_config(), expander).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let paths = vec![
            "Library/t-a-m-i-t-t-i/noise.txt".to_owned(),
            "Downloads/たみっち.jpg".to_owned(),
        ];
        apply_discovery_batch(
            &source,
            &mut paths.into_iter().map(PathBuf::from).collect(),
            ReadingSink::None,
            None,
        )
        .expect("index fixture files");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("tamitti").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let target = snapshot.results().first().expect("top result");
        assert_eq!(
            target.field_value(PATH_FIELD, 0),
            Some("Downloads/たみっち.jpg")
        );
        assert_eq!(target.field_value(NAME_FIELD, 0), Some("たみっち.jpg"));
        assert_eq!(target.field_value(STEM_FIELD, 0), Some("たみっち"));

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn file_fields_separate_simple_and_recognized_compound_extensions() {
        let archive = file_item(PathBuf::from("dist/archive.tar.gz"));
        let extensions = archive
            .fields()
            .iter()
            .find(|field| field.id().as_str() == EXTENSION_FIELD)
            .expect("extension field");
        assert_eq!(extensions.values(), ["gz", "tar.gz"]);

        let hidden = file_item(PathBuf::from(".gitignore"));
        assert_eq!(
            hidden
                .fields()
                .iter()
                .find(|field| field.id().as_str() == STEM_FIELD)
                .expect("stem")
                .values(),
            [".gitignore"]
        );
        assert!(
            hidden
                .fields()
                .iter()
                .all(|field| field.id().as_str() != EXTENSION_FIELD)
        );

        for path in ["report.", "odd..gz"] {
            let item = file_item(PathBuf::from(path));
            let values = item
                .fields()
                .iter()
                .find(|field| field.id().as_str() == EXTENSION_FIELD)
                .map(|field| field.values());
            if path == "report." {
                assert!(values.is_none());
            } else {
                assert_eq!(values.expect("simple extension"), ["gz"]);
            }
        }
    }

    #[test]
    fn compound_extension_and_original_boundaries_rank_and_highlight_on_the_path() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(file_item(PathBuf::from("dist/archive.tar.gz")))
                    .upsert(file_item(PathBuf::from("dist/tar.gz-notes.txt")))
                    .upsert(file_item(PathBuf::from("src/HTTPServer.rs")))
                    .upsert(file_item(PathBuf::from("src/http_config.rs")))
                    .upsert(file_item(PathBuf::from("src/module/report.txt"))),
            )
            .expect("files");
        source.set_state(SourceState::Ready).expect("ready");

        let complete = |query: &str| {
            let revision = engine.set_query(query).expect("query");
            wait_until(|| {
                engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                })
            });
            engine.latest_snapshot().expect("complete snapshot")
        };

        let extension = complete("tar.gz");
        let result = extension.results().first().expect("compound extension");
        assert_eq!(result.item_id().key_utf8(), Some("dist/archive.tar.gz"));
        assert!(result.evidence().iter().any(|evidence| {
            evidence.field_id().as_str() == EXTENSION_FIELD && evidence.value_index() == 1
        }));
        let candidate = Candidate::from_result(result).expect("display path");
        assert_eq!(
            candidate.highlight_ranges,
            vec!["dist/archive.".len().."dist/archive.tar.gz".len()]
        );

        for (query, key) in [
            ("server", "src/HTTPServer.rs"),
            ("config", "src/http_config.rs"),
        ] {
            let snapshot = complete(query);
            let result = snapshot
                .results()
                .iter()
                .find(|result| result.item_id().key_utf8() == Some(key))
                .expect("boundary result");
            assert!(result.evidence().iter().any(|evidence| {
                evidence.field_id().as_str() == STEM_FIELD
                    && evidence.quality() == MatchQuality::Word
            }));
        }

        let path_abbreviation = complete("smt");
        assert!(path_abbreviation.results().iter().any(|result| {
            result.item_id().key_utf8() == Some("src/module/report.txt")
                && result
                    .evidence()
                    .iter()
                    .any(|evidence| evidence.field_id().as_str() == PATH_FIELD)
        }));

        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn english_identifier_typos_are_bounded_to_long_plain_stems() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(Item::new("document").field(STEM_FIELD, "document"))
                    .upsert(Item::new("typed-exact").field(STEM_FIELD, "docuemnt"))
                    .upsert(Item::new("short").field(STEM_FIELD, "readme"))
                    .upsert(Item::new("version").field(STEM_FIELD, "v1.2"))
                    .upsert(Item::new("dose").field(STEM_FIELD, "20mg"))
                    .upsert(Item::new("language").field(STEM_FIELD, "C++")),
            )
            .expect("fixed corpus");
        source.set_state(SourceState::Ready).expect("ready corpus");

        let complete = |query: &str| {
            let revision = engine.set_query(query).expect("query");
            wait_until(|| {
                engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                })
            });
            engine.latest_snapshot().expect("complete snapshot")
        };
        let target = |snapshot: &Snapshot, key: &str| {
            snapshot
                .results()
                .iter()
                .position(|result| result.item_id().key_utf8() == Some(key))
        };

        for (query, operation) in [
            ("documment", TypoOperation::DuplicateInput),
            ("docment", TypoOperation::Deletion),
            ("docunent", TypoOperation::Substitution),
            ("docuemnt", TypoOperation::AdjacentTransposition),
            ("documentx", TypoOperation::Insertion),
        ] {
            let snapshot = complete(query);
            let position = target(&snapshot, "document").expect("corrected document");
            if query == "docuemnt" {
                assert_eq!(target(&snapshot, "typed-exact"), Some(0));
                assert!(position > 0);
            }
            let result = &snapshot.results()[position];
            assert_eq!(result.evidence()[0].quality(), MatchQuality::Corrected);
            assert_eq!(result.evidence()[0].provider(), None);
            assert_eq!(result.evidence()[0].representation_kind(), None);
            assert!(
                result.evidence()[0]
                    .typo_steps()
                    .iter()
                    .any(|step| step.operation == operation),
                "{query}"
            );
            assert_eq!(result.highlights()[0].byte_range(), &(0.."document".len()));
        }

        let exact = complete("document");
        assert_eq!(target(&exact, "document"), Some(0));
        for query in ["readne", "readmee", "v1.3", "2mg", "C#", "documantx"] {
            assert!(complete(query).results().is_empty(), "{query}");
        }

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn actual_provider_key_paths_correct_typos_without_crossing_short_or_protected_spans() {
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC provider");
        let field = kasane_engine::FieldId::new(STEM_FIELD);
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("dictionary-free CLI profile");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .set_representation_provider(
                provider.identity(),
                RepresentationState::Ready {
                    generation: provider.identity().generation(),
                },
            )
            .expect("reading provider state");
        let mut batch = Batch::new();
        for (key, stem) in [
            ("common", "今回"),
            ("medical", "消化器内科"),
            ("person", "山田太郎"),
            ("mixed", "東京CT"),
            ("dose", "今回2mg"),
            ("symbol", "今回+C++"),
        ] {
            let mut item = Item::new(key)
                .field(STEM_FIELD, stem)
                .field(PATH_FIELD, format!("fixture/{stem}.txt"));
            for representation in provider
                .representations(CandidateText::new(&field, 0, stem))
                .expect("provider representations")
            {
                item = item.representation(representation);
            }
            batch = batch.upsert(item);
        }
        batch = batch
            .upsert(Item::new("near-dose").field(STEM_FIELD, "今回20mg"))
            .upsert(Item::new("near-symbol").field(STEM_FIELD, "今回+C"))
            .upsert(Item::new("short-kana").field(STEM_FIELD, "と"))
            .upsert(Item::new("to-exact").field(STEM_FIELD, "to"))
            .upsert(Item::new("english-exact").field(STEM_FIELD, "yamadataroux"));
        source.apply_batch(batch).expect("fixed corpus");
        source.set_state(SourceState::Ready).expect("ready corpus");

        let complete = |query: &str| {
            let revision = engine.set_query(query).expect("query");
            wait_until(|| {
                engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                })
            });
            let snapshot = engine.latest_snapshot().expect("complete snapshot");
            assert!(snapshot.limitations().is_empty(), "query {query}");
            snapshot
        };
        fn target<'a>(snapshot: &'a Snapshot, key: &str) -> Option<&'a SearchResult> {
            snapshot
                .results()
                .iter()
                .find(|result| result.item_id().key_utf8() == Some(key))
        }

        let omitted = complete("shkakinaika");
        let medical = target(&omitted, "medical").expect("vowel omission reaches medical");
        assert_eq!(medical.evidence()[0].quality(), MatchQuality::Corrected);
        assert!(
            medical.evidence()[0]
                .typo_steps()
                .iter()
                .any(|step| step.operation == TypoOperation::InternalVowelRunOmission)
        );
        assert_eq!(
            medical.highlights()[0].byte_range(),
            &(0.."消化器内科".len())
        );
        assert!(
            match_detail_annotation(medical)
                .expect("match details")
                .contains("consonant abbreviation")
        );

        for (query, operation) in [
            ("yamadataroux", TypoOperation::Insertion),
            ("yamadatarpu", TypoOperation::Substitution),
            ("yamadatraou", TypoOperation::AdjacentTransposition),
            ("yamadattarou", TypoOperation::DuplicateInput),
        ] {
            let snapshot = complete(query);
            let person = target(&snapshot, "person").expect("typing correction reaches person");
            assert_eq!(
                person.evidence()[0].quality(),
                MatchQuality::Corrected,
                "{query}"
            );
            assert!(
                person.evidence()[0]
                    .typo_steps()
                    .iter()
                    .any(|step| step.operation == operation),
                "{query}"
            );
        }
        let english = complete("yamadataroux");
        assert_eq!(
            english.results()[0].item_id().key_utf8(),
            Some("english-exact")
        );

        let mixed = complete("toukyouCT");
        assert!(target(&mixed, "mixed").is_some());
        for query in ["ko", "こん"] {
            let snapshot = complete(query);
            assert!(target(&snapshot, "common").is_some(), "{query}");
            let diagnosis = engine
                .diagnose_candidate(
                    &ItemId::new(source.id().clone(), "common"),
                    snapshot.query_revision(),
                )
                .expect("indexed reading candidate");
            assert_eq!(diagnosis.priority_at_query_start, Some(true), "{query}");
        }
        let short = complete("shk");
        assert!(target(&short, "medical").is_none());
        // Two letters are read as kana too (ho reaches 保存), below the literal.
        let two_letters = complete("to");
        assert!(target(&two_letters, "short-kana").is_some());
        assert_eq!(
            two_letters.results()[0].item_id().key_utf8(),
            Some("to-exact")
        );
        let dose = complete("2mg");
        assert!(target(&dose, "near-dose").is_none());
        let symbol = complete("C++");
        assert!(target(&symbol, "near-symbol").is_none());
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn migemo_stem_match_highlights_the_original_japanese_path() {
        let expander = StaticExpander::new().with("tamitti", "たみっち", InterpretationKind::Kana);
        let engine = Engine::new(cli_engine_config(), expander).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("Downloads/たみっち.jpg")))
            .expect("file");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("tamitti").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let result = snapshot.results().first().expect("result");
        assert!(
            result
                .highlights()
                .iter()
                .any(|highlight| highlight.field_id().as_str() == STEM_FIELD)
        );
        let candidate = Candidate::from_result(result).expect("path field");
        assert_eq!(candidate.highlight_ranges, vec![10..22]);
        assert_eq!(
            candidate.render_path(),
            format!("Downloads/{MATCH_STYLE}たみっち{RESET_STYLE}.jpg")
        );
        assert_eq!(candidate.path, Path::new("Downloads/たみっち.jpg"));
        assert_eq!(
            Candidate::from_result_with_details(result, true)
                .expect("detailed path")
                .match_annotation
                .as_deref(),
            Some("[match: stem=reading exact/kana]")
        );

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn optional_match_details_disclose_dictionary_expansion() {
        let expander =
            StaticExpander::new().with("syokaki", "消化器", InterpretationKind::DictionaryExact);
        let engine = Engine::new(cli_engine_config(), expander).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("clinic/消化器.txt")))
            .expect("file");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("syokaki").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let detailed =
            Candidate::from_result_with_details(snapshot.results().first().expect("result"), true)
                .expect("detailed path");
        assert_eq!(
            detailed.match_annotation.as_deref(),
            Some("[match: stem=reading exact/dictionary exact]")
        );

        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn alias_match_displays_provider_and_confidence() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let original = "醫學";
        let alias = "医学";
        let provider =
            ProviderIdentity::new("curated-aliases", "fixture-1", 1).expect("provider identity");
        source
            .upsert(
                Item::new("old/醫學.txt")
                    .field(STEM_FIELD, original)
                    .field(NAME_FIELD, "醫學.txt")
                    .field(PATH_FIELD, "old/醫學.txt")
                    .representation(RepresentationInput::new(
                        RepresentationKind::Alias,
                        alias,
                        vec![OriginSpan::new(
                            kasane_engine::FieldId::new(STEM_FIELD),
                            0,
                            0..original.len(),
                            0..alias.len(),
                        )],
                        provider,
                        Confidence::from_percent(87).expect("confidence"),
                        4,
                    )),
            )
            .expect("alias candidate");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query(alias).expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let candidate = Candidate::from_result(snapshot.results().first().expect("result"))
            .expect("path field");
        assert_eq!(
            candidate.match_annotation.as_deref(),
            Some("[alias: curated-aliases 87%]")
        );
        assert_eq!(
            candidate.render_path(),
            format!(
                "old/{MATCH_STYLE}醫學{RESET_STYLE}.txt {DIM_STYLE}[alias: curated-aliases 87%]{RESET_STYLE}"
            )
        );
        let detailed =
            Candidate::from_result_with_details(snapshot.results().first().expect("result"), true)
                .expect("detailed path");
        assert_eq!(
            detailed.match_annotation.as_deref(),
            Some("[match: stem=alias exact/alias via curated-aliases 87%]")
        );

        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn optional_match_details_name_the_original_field_and_transformation() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("clinic/document.txt")))
            .expect("file");
        source.set_state(SourceState::Ready).expect("ready");

        for (query, expected) in [
            ("docuemnt", "[match: stem=corrected/typo]"),
            ("clinic", "[match: parent=normalized exact/literal]"),
        ] {
            let revision = engine.set_query(query).expect("query");
            wait_until(|| {
                engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot.query_revision() == revision
                        && snapshot.coverage() == Coverage::Complete
                })
            });
            let snapshot = engine.latest_snapshot().expect("snapshot");
            let detailed = Candidate::from_result_with_details(
                snapshot.results().first().expect("result"),
                true,
            )
            .expect("detailed path");
            assert_eq!(detailed.match_annotation.as_deref(), Some(expected));
        }

        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn generated_reading_match_is_disclosed_as_a_hypothesis() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let original = "未知語";
        let reading = "michigo";
        let provider =
            ProviderIdentity::new("reading-model", "fixture-1", 1).expect("provider identity");
        source
            .upsert(
                Item::new("model/未知語.txt")
                    .field(STEM_FIELD, original)
                    .field(NAME_FIELD, "未知語.txt")
                    .field(PATH_FIELD, "model/未知語.txt")
                    .representation(RepresentationInput::new(
                        RepresentationKind::GeneratedReadingRomaji,
                        reading,
                        vec![OriginSpan::new(
                            kasane_engine::FieldId::new(STEM_FIELD),
                            0,
                            0..original.len(),
                            0..reading.len(),
                        )],
                        provider,
                        Confidence::from_percent(40).expect("confidence"),
                        20,
                    )),
            )
            .expect("generated candidate");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query(reading).expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let candidate = Candidate::from_result(snapshot.results().first().expect("result"))
            .expect("path field");
        assert_eq!(
            candidate.match_annotation.as_deref(),
            Some("[generated reading: reading-model 40%]")
        );
        assert!(
            candidate
                .render_path()
                .contains("\x1b[2m[generated reading: reading-model 40%]\x1b[0m")
        );

        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn path_and_name_highlights_merge_on_the_displayed_path() {
        let engine = Engine::new(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("src/report.md")))
            .expect("file");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("src/report.md report.md").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let result = snapshot.results().first().expect("result");
        for field in [PATH_FIELD, NAME_FIELD] {
            assert!(
                result
                    .highlights()
                    .iter()
                    .any(|highlight| highlight.field_id().as_str() == field)
            );
        }
        let candidate = Candidate::from_result(result).expect("path field");
        assert_eq!(candidate.highlight_ranges, vec![0.."src/report.md".len()]);
        assert_eq!(
            candidate.render_path(),
            format!("{MATCH_STYLE}src/report.md{RESET_STYLE}")
        );

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn highlighting_preserves_graphemes_and_escapes_control_and_bidi_characters() {
        let engine = Engine::new(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let path = PathBuf::from("src/a\u{301}\n\u{202e}.rs");
        source.upsert(file_item(path.clone())).expect("file");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("a\u{301}").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let result = snapshot.results().first().expect("result");
        let candidate = Candidate::from_result(result).expect("path field");
        let rendered = candidate.render_path();
        assert_eq!(candidate.path, path);
        assert!(rendered.contains(&format!("{MATCH_STYLE}a\u{301}{RESET_STYLE}")));
        assert!(rendered.contains("\\n\\u{202e}.rs"));
        assert!(!rendered.contains('\n'));
        assert!(!rendered.contains('\u{202e}'));
        assert_eq!(
            escape_display_text("\u{061c}\u{200e}\u{2028}"),
            "\\u{61c}\\u{200e}\\u{2028}"
        );

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn cli_profile_orders_equal_matches_by_stem_name_then_path() {
        let engine = Engine::new(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(
                        Item::new("stem")
                            .field(STEM_FIELD, "needle")
                            .field(PATH_FIELD, "one.bin"),
                    )
                    .upsert(
                        Item::new("name")
                            .field(NAME_FIELD, "needle")
                            .field(PATH_FIELD, "two.bin"),
                    )
                    .upsert(Item::new("path").field(PATH_FIELD, "needle")),
            )
            .expect("fixture files");
        source.set_state(SourceState::Ready).expect("ready");

        let revision = engine.set_query("needle").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let ranked = snapshot
            .results()
            .iter()
            .map(|result| {
                (
                    result.item_id().key_utf8().expect("fixture"),
                    result.score().cost(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(ranked, [("stem", 0), ("name", 2), ("path", 8)]);

        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn rendered_status_discloses_limited_results() {
        let shared = Shared::new();
        {
            let mut state = shared.lock();
            state.view.status = SearchStatus::Complete;
            state.view.limited = true;
        }

        assert!(shared.render("").contains(" · limited"));
    }

    #[test]
    fn coalesced_repaint_prints_the_last_queued_view() {
        struct CountingPrinter(Arc<std::sync::atomic::AtomicUsize>);
        impl ExternalPrinter for CountingPrinter {
            fn print(&mut self, _message: String) -> rustyline::Result<()> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let printed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared = Arc::new(Shared::new());
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = thread::spawn({
            let shared = Arc::clone(&shared);
            let printed = Arc::clone(&printed);
            move || repaint_loop(CountingPrinter(printed), rx, shared)
        });
        tx.send(()).expect("first repaint");
        wait_until(|| printed.load(Ordering::Relaxed) == 1);
        tx.send(()).expect("last repaint");
        for _ in 0..100 {
            let _ = tx.try_send(());
        }
        drop(tx);
        worker.join().expect("repaint worker");
        assert!(
            (2..=3).contains(&printed.load(Ordering::Relaxed)),
            "the final update must print without redrawing every queued update"
        );
    }

    #[test]
    #[ignore = "manual active-search idle CPU comparison"]
    fn idle_active_search_cpu_fixture() {
        let engine = Engine::new(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("alpha.txt")))
            .expect("original file");
        source
            .set_representation_state(RepresentationState::Building {
                generation: 1,
                completed: 0,
                pending: 1,
            })
            .expect("reading pending");
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");
        let shared = Arc::new(Shared::new());
        shared.publish_discovery_ready(1, DiscoveryStats::default());
        shared.publish_reading_active();
        shared.observe_input("zzznone");
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn({
            let engine = engine.clone();
            let shared = Arc::clone(&shared);
            move || search_loop(engine, shared, repaint_tx)
        });
        wait_until(|| matches!(shared.lock().view.status, SearchStatus::Complete));
        thread::sleep(Duration::from_secs(5));
        shared.stop();
        worker.join().expect("search worker");
        eprintln!(
            "idle search iterations: {}",
            shared.search_loop_iterations.load(Ordering::Relaxed)
        );
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    #[ignore = "manual quiet-search notifier shutdown comparison"]
    fn notifier_stop_latency_fixture() {
        for sample in 0..32 {
            let engine = Engine::new(cli_engine_config(), LiteralOnly).expect("engine");
            let source = engine.create_source(SOURCE_ID).expect("source");
            source
                .upsert(file_item(PathBuf::from("alpha.txt")))
                .expect("original file");
            source
                .set_representation_state(RepresentationState::Building {
                    generation: 1,
                    completed: 0,
                    pending: 1,
                })
                .expect("reading pending");
            source
                .set_state(SourceState::Ready)
                .expect("discovery ready");
            let shared = Arc::new(Shared::new());
            shared.publish_discovery_ready(1, DiscoveryStats::default());
            shared.publish_reading_active();
            shared.observe_input("zzznone");
            let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
            let worker = thread::spawn({
                let engine = engine.clone();
                let shared = Arc::clone(&shared);
                move || search_loop(engine, shared, repaint_tx)
            });
            wait_until(|| matches!(shared.lock().view.status, SearchStatus::Complete));
            thread::sleep(Duration::from_millis(3));
            let started = Instant::now();
            shared.stop();
            worker.join().expect("search worker");
            eprintln!(
                "stop_search_join_us {sample} {}",
                started.elapsed().as_micros()
            );
            engine.shutdown().expect("engine shutdown");
        }
    }

    #[test]
    fn completed_search_receives_files_added_by_discovery() {
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        shared.observe_input("late");
        let worker_engine = engine.clone();
        let worker_shared = Arc::clone(&shared);
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            search_loop(worker_engine, worker_shared, repaint_tx);
        });

        wait_until(|| matches!(shared.lock().view.status, SearchStatus::Complete));
        source
            .upsert(Item::new("late-file.rs").field(PATH_FIELD, "late-file.rs"))
            .expect("add discovered file");
        wait_until(|| {
            shared
                .lock()
                .view
                .candidates
                .iter()
                .any(|candidate| candidate.path == Path::new("late-file.rs"))
        });

        shared.stop();
        worker.join().expect("search worker");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn provider_initialization_does_not_hold_original_discovery_or_the_active_query() {
        let root = temporary_directory("parallel-reading-init");
        fs::write(root.join("今回.txt"), []).expect("fixture file");
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let (gate_tx, gate_rx) = mpsc::sync_channel(0);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                move || {
                    gate_rx
                        .recv_timeout(Duration::from_secs(10))
                        .map_err(|error| format!("fixture initialization gate: {error}"))?;
                    reading::JapaneseReadingProvider::new()
                },
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        let discovery_source = source.clone();
        let discovery_shared = Arc::clone(&shared);
        let discovery_root = root.clone();
        let discovery_worker = thread::spawn(move || {
            discover_files_with_tickets(
                discovery_root,
                discovery_source,
                discovery_shared,
                ticket_tx,
            )
        });
        discovery_worker
            .join()
            .expect("discovery task")
            .expect("raw discovery finishes while provider is held");
        assert_eq!(shared.lock().discovery.indexed, 1);
        assert_eq!(shared.lock().reading.unadmitted, 1);
        assert!(matches!(
            shared.lock().reading.status,
            ReadingStatus::Initializing
        ));
        let revision = engine.set_query("konkai").expect("query before reading");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                    && snapshot.known_items() == 1
                    && snapshot.results().is_empty()
            })
        });
        shared.observe_input("konkai");
        assert!(shared.render("konkai").contains("readings initializing"));
        gate_tx.send(()).expect("release provider initialization");
        reading_worker.join().expect("reading task");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.field_value(STEM_FIELD, 0) == Some("今回"))
            })
        });
        assert!(matches!(shared.lock().reading.status, ReadingStatus::Ready));
        engine.shutdown().expect("shutdown");
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    fn provider_initialization_failure_keeps_originals_searchable_and_reports_reading_error() {
        let root = temporary_directory("failed-reading-init");
        fs::write(root.join("今回.txt"), []).expect("fixture file");
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Err::<reading::JapaneseReadingProvider, _>("injected failure".to_owned()),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        reading_worker.join().expect("reading task");
        discover_files_with_tickets(root.clone(), source, Arc::clone(&shared), ticket_tx)
            .expect("discovery succeeds independently");
        assert!(matches!(
            shared.lock().discovery.status,
            DiscoveryStatus::Ready
        ));
        assert!(matches!(
            shared.lock().reading.status,
            ReadingStatus::Failed(_)
        ));
        let reading = shared.lock().reading.clone();
        assert_eq!(reading.registered_total, 0);
        assert_eq!(reading.terminal_total, 0);
        assert!(reading.active_tickets.is_empty());
        let revision = engine.set_query("今回").expect("literal query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot.known_items() == 1
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.field_value(STEM_FIELD, 0) == Some("今回"))
            })
        });
        shared.observe_input("今回");
        assert!(
            shared
                .render("今回")
                .contains("reading error: cannot initialize Japanese readings")
        );
        assert!(!shared.render("今回").contains("discovery error"));
        engine.shutdown().expect("shutdown");
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    fn deleted_original_is_rejected_before_a_deferred_reading_ticket_is_analyzed() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let (gate_tx, gate_rx) = mpsc::sync_channel(0);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = HeldReadingProvider {
            identity: ProviderIdentity::new("stale-ticket-fixture", "v1", 1)
                .expect("provider identity"),
            release: Arc::new((Mutex::new(true), Condvar::new())),
            calls: Arc::clone(&calls),
        };
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                move || {
                    gate_rx
                        .recv_timeout(Duration::from_secs(10))
                        .map_err(|error| format!("fixture gate: {error}"))?;
                    Ok(provider)
                },
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        apply_discovery_batch(
            &source,
            &mut vec![PathBuf::from("今回.txt")],
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("original registration and ticket");
        assert_eq!(shared.lock().reading.unadmitted, 1);
        source
            .remove("今回.txt")
            .expect("delete original before admission");
        drop(ticket_tx);
        gate_tx.send(()).expect("release provider setup");
        reading_worker.join().expect("reading task");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(shared.lock().reading.unadmitted, 0);
        assert!(matches!(shared.lock().reading.status, ReadingStatus::Ready));
        assert_eq!(shared.lock().reading.outcomes.stale, 1);
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn ineligible_and_unknown_names_finish_without_claiming_a_reading() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = HeldReadingProvider {
            identity: ProviderIdentity::new("unknown-reading-fixture", "v1", 1)
                .expect("provider identity"),
            release: Arc::new((Mutex::new(true), Condvar::new())),
            calls: Arc::clone(&calls),
        };
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Ok(provider),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        apply_discovery_batch(
            &source,
            &mut vec![PathBuf::from("今回.txt"), PathBuf::from("report.txt")],
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("original registration");
        drop(ticket_tx);
        reading_worker.join().expect("reading task");
        let reading = shared.lock().reading.clone();
        assert_eq!(reading.registered_total, 1);
        assert_eq!(reading.terminal_total, 1);
        assert_eq!(reading.outcomes.unknown, 1);
        assert_eq!(reading.outcomes.ineligible, 1);
        assert_eq!(reading.status, ReadingStatus::Ready);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 2);
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn analysis_failure_is_reported_separately_from_searchable_originals() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let provider = RejectingReadingProvider(
            ProviderIdentity::new("rejecting-reading-fixture", "v1", 1).expect("provider identity"),
        );
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Ok(provider),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        let mut paths = vec![PathBuf::from("今回.txt")];
        apply_discovery_batch(
            &source,
            &mut paths,
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("original registration");
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");
        shared.publish_discovery_ready(1, DiscoveryStats::default());
        drop(ticket_tx);
        reading_worker.join().expect("reading task");
        assert!(matches!(
            shared.lock().reading.status,
            ReadingStatus::Failed(_)
        ));
        assert_eq!(shared.lock().reading.outcomes.provider_failed, 1);
        shared.observe_input("今回");
        assert!(shared.render("今回").contains("injected analysis failure"));
        let revision = engine.set_query("今回").expect("literal query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.field_value(STEM_FIELD, 0) == Some("今回"))
                    && snapshot
                        .representation_states()
                        .iter()
                        .any(|(_, state)| matches!(state, RepresentationState::Failed { .. }))
            })
        });
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn saturated_reading_queue_keeps_discovery_moving_and_drains_every_ticket() {
        const FILE_COUNT: usize = 1_030;
        let root = temporary_directory("reading-queue-saturation");
        for number in 0..FILE_COUNT {
            fs::write(root.join(format!("今回-{number:04}.txt")), []).expect("fixture file");
        }
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = HeldReadingProvider {
            identity: ProviderIdentity::new("held-reading-fixture", "v1", 1)
                .expect("provider identity"),
            release: Arc::clone(&release),
            calls: Arc::clone(&calls),
        };
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Ok(provider),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        let discovery_source = source.clone();
        let discovery_shared = Arc::clone(&shared);
        let discovery_root = root.clone();
        let discovery_worker = thread::spawn(move || {
            discover_files_with_tickets(
                discovery_root,
                discovery_source,
                discovery_shared,
                ticket_tx,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = shared.lock();
            let discovery_ready = matches!(state.discovery.status, DiscoveryStatus::Ready)
                && state.discovery.indexed == FILE_COUNT;
            let backlog = state.reading.unadmitted;
            let retry_waiting = state.reading.retry_waiting;
            drop(state);
            let provider_running = calls.load(std::sync::atomic::Ordering::Acquire) > 0;
            let queue_filled = engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.representation_states().iter().any(|(_, status)| {
                    matches!(status, RepresentationState::Building { pending, .. } if *pending >= 1_024)
                })
            });
            if discovery_ready
                && provider_running
                && queue_filled
                && backlog > 0
                && retry_waiting > 0
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "discovery did not finish ahead of the held reading queue"
            );
            thread::sleep(Duration::from_millis(1));
        }
        discovery_worker
            .join()
            .expect("discovery task")
            .expect("discovery has no queue admission wait");
        let revision = engine.set_query("今回-1029").expect("raw stem query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.field_value(STEM_FIELD, 0) == Some("今回-1029"))
            })
        });
        let (lock, signal) = &*release;
        *lock.lock().expect("release gate lock") = true;
        signal.notify_all();
        reading_worker.join().expect("reading task");
        // The provider opts into stem and name for these root-level files;
        // path and extension never enter the reading analyzer.
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Acquire),
            2 * FILE_COUNT
        );
        assert_eq!(shared.lock().reading.unadmitted, 0);
        assert!(matches!(shared.lock().reading.status, ReadingStatus::Ready));
        let reading = shared.lock().reading.clone();
        assert_eq!(reading.registered_total, FILE_COUNT);
        assert_eq!(reading.terminal_total, FILE_COUNT);
        assert_eq!(reading.outcomes.unknown, FILE_COUNT);
        assert!(reading.outcomes.retry_pending >= 1);
        assert_eq!(reading.retry_waiting, 0);
        engine.shutdown().expect("shutdown");
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    fn stopping_the_cli_discards_unstarted_reading_jobs_after_the_active_provider_returns() {
        const FILE_COUNT: usize = 200;
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = HeldReadingProvider {
            identity: ProviderIdentity::new("cancel-reading-fixture", "v1", 1)
                .expect("provider identity"),
            release: Arc::clone(&release),
            calls: Arc::clone(&calls),
        };
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Ok(provider),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        let mut paths = (0..FILE_COUNT)
            .map(|number| PathBuf::from(format!("今回-{number:04}.txt")))
            .collect::<Vec<_>>();
        apply_discovery_batch(
            &source,
            &mut paths,
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("register files and tickets");
        wait_until(|| {
            calls.load(std::sync::atomic::Ordering::Acquire) == 1
                && shared.lock().reading.unadmitted == 0
        });
        let started = Instant::now();
        shared.stop();
        thread::sleep(Duration::from_millis(30));
        let (lock, signal) = &*release;
        *lock.lock().expect("release gate lock") = true;
        signal.notify_all();
        drop(ticket_tx);
        reading_worker.join().expect("reading task");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(shared.lock().reading.outcomes.cancelled, FILE_COUNT);
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.representation_states().iter().any(|(_, state)| {
                    matches!(state, RepresentationState::Failed { detail, .. } if detail.contains("cancelled"))
                })
            })
        });
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn stopping_during_full_queue_admission_does_not_wait_for_every_ticket() {
        const FILE_COUNT: usize = 1_030;
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = HeldReadingProvider {
            identity: ProviderIdentity::new("full-queue-cancel-fixture", "v1", 1)
                .expect("provider identity"),
            release: Arc::clone(&release),
            calls: Arc::clone(&calls),
        };
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(8);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let reading_worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                || Ok(provider),
                |_| reading::ReadingSelectionDiagnostics::default(),
            );
        });
        let mut paths = (0..FILE_COUNT)
            .map(|number| PathBuf::from(format!("今回-{number:04}.txt")))
            .collect::<Vec<_>>();
        apply_discovery_batch(
            &source,
            &mut paths,
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("register tickets without waiting for provider");
        wait_until(|| {
            calls.load(std::sync::atomic::Ordering::Acquire) == 1
                && shared.lock().reading.unadmitted > 0
                && engine.latest_snapshot().is_ok_and(|snapshot| {
                    snapshot.representation_states().iter().any(|(_, state)| {
                        matches!(state, RepresentationState::Building { pending, .. } if *pending >= 1_024)
                    })
                })
        });
        let started = Instant::now();
        shared.stop();
        thread::sleep(Duration::from_millis(30));
        let (lock, signal) = &*release;
        *lock.lock().expect("release gate lock") = true;
        signal.notify_all();
        drop(ticket_tx);
        reading_worker.join().expect("reading task");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Acquire), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn completed_discovery_keeps_search_live_until_reading_arrives() {
        let expander = StaticExpander::new().with("konkai", "こんかい", InterpretationKind::Kana);
        let engine = Engine::new(cli_engine_config(), expander).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(file_item(PathBuf::from("今回.txt")))
            .expect("original file");
        source
            .set_representation_state(RepresentationState::Building {
                generation: 1,
                completed: 0,
                pending: 1,
            })
            .expect("reading pending");
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let shared = Arc::new(Shared::new());
        shared.publish_discovery_ready(1, DiscoveryStats::default());
        shared.publish_reading_active();
        let worker_engine = engine.clone();
        let worker_shared = Arc::clone(&shared);
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || search_loop(worker_engine, worker_shared, repaint_tx));

        shared.observe_input("konkai");
        wait_until(|| {
            let state = shared.lock();
            state.view.query == "konkai"
                && state.view.candidates.is_empty()
                && matches!(state.view.status, SearchStatus::Complete)
        });
        assert!(shared.render("konkai").contains("1 readings…"));

        source
            .upsert(file_item(PathBuf::from("今回.txt")).field("test-reading", "こんかい"))
            .expect("late reading");
        source
            .set_representation_state(RepresentationState::Ready { generation: 1 })
            .expect("readings ready");
        wait_until(|| {
            let state = shared.lock();
            state.view.reading_pending == 0
                && state
                    .view
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == Path::new("今回.txt"))
        });
        assert!(!shared.render("konkai").contains("readings…"));

        shared.stop();
        worker.join().expect("search worker");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn dictionary_reading_provider_matches_konkai_without_a_kanji_dictionary_entry() {
        let expander = StaticExpander::new().with("konkai", "こんかい", InterpretationKind::Kana);
        let engine = Engine::new(cli_engine_config(), expander).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let mut paths = vec![PathBuf::from("今回.txt")];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("original and ticket");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let revision = engine.set_query("konkai").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.item_id().key() == OsStr::new("今回.txt"))
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert_eq!(
            snapshot.results()[0].field_value(STEM_FIELD, 0),
            Some("今回")
        );

        queue.shutdown().expect("reading worker shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn dictionary_free_queries_find_parent_readings_and_extension_bound_name_readings() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let mut paths = vec![
            PathBuf::from("消化器内科/notes.txt"),
            PathBuf::from("消化器内科/other.txt"),
            PathBuf::from("消化器外科/notes.txt"),
            PathBuf::from("fixture/今回.txt"),
            PathBuf::from("fixture/今回.md"),
            PathBuf::from("fixture/タミッチ.jpg"),
            PathBuf::from("fixture/たみっち.png"),
        ];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("originals and reading tickets");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let parent_revision = engine
            .set_query("shoukakinaika")
            .expect("dictionary-free parent query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == parent_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("parent snapshot");
        let parent_target = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new("消化器内科/notes.txt"))
            .expect("parent reading target");
        assert_eq!(
            parent_target.field_value(PARENT_FIELD, 0),
            Some("消化器内科")
        );
        assert!(
            parent_target
                .evidence()
                .iter()
                .any(|evidence| evidence.field_id().as_str() == PARENT_FIELD)
        );
        assert!(
            parent_target
                .highlights()
                .iter()
                .any(|highlight| highlight.field_id().as_str() == PARENT_FIELD)
        );
        let projected = Candidate::from_result(parent_target).expect("path projection");
        assert_eq!(projected.highlight_ranges, vec![0.."消化器内科".len()]);
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("消化器外科/notes.txt"))
        );

        let suffix_revision = engine.set_query("naika").expect("parent suffix query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == suffix_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("parent suffix snapshot")
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("消化器内科/notes.txt"))
        );
        assert!(
            engine
                .memory_diagnostics()
                .expect("shared parent memory")
                .parent_representation_intern_hits
                >= 3
        );
        let removed = source
            .remove("消化器内科/notes.txt")
            .expect("remove one shared-parent file");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == suffix_revision
                    && snapshot.store_revision() >= removed.store_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let after_remove = engine.latest_snapshot().expect("post-removal snapshot");
        assert!(
            after_remove
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("消化器内科/other.txt"))
        );
        assert!(
            !after_remove
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("消化器内科/notes.txt"))
        );

        let name_revision = engine.set_query("konkai.txt").expect("full name query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == name_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("name snapshot");
        let name_target = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new("fixture/今回.txt"))
            .expect("name reading target");
        assert!(name_target.evidence().iter().any(|evidence| {
            evidence.field_id().as_str() == NAME_FIELD
                && evidence.representation_kind()
                    == Some(kasane_engine::RepresentationKind::ReadingMixedRomaji)
        }));
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("fixture/今回.md"))
        );

        let kana_revision = engine
            .set_query("たみっち.jpg")
            .expect("kana-kind full name query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == kana_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("kana snapshot");
        assert!(
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("fixture/タミッチ.jpg"))
        );
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("fixture/たみっち.png"))
        );

        queue.shutdown().expect("reading worker shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn dictionary_free_search_finds_the_tail_of_a_long_name_with_original_highlights() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let target_name = format!("今回{}消化器内科.txt", "x".repeat(520));
        let other_name = format!("今回{}消化器外科.txt", "x".repeat(520));
        let continuous_name = format!("{}消化器内科.txt", "記".repeat(170));
        let continuous_other = format!("{}消化器外科.txt", "記".repeat(170));
        let mut paths = vec![
            PathBuf::from(&target_name),
            PathBuf::from(&other_name),
            PathBuf::from(&continuous_name),
            PathBuf::from(&continuous_other),
        ];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("originals and tickets");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let revision = engine
            .set_query("shoukakinaika.txt")
            .expect("tail name query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let target = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new(&target_name))
            .expect("long target found through reading");
        assert!(
            target
                .evidence()
                .iter()
                .any(|evidence| evidence.field_id().as_str() == NAME_FIELD)
        );
        let tail_start = "今回".len() + 520;
        assert!(target.highlights().iter().any(|highlight| {
            highlight.field_id().as_str() == NAME_FIELD
                && highlight.byte_range().start >= tail_start
        }));
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new(&other_name))
        );
        let continuous = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new(&continuous_name))
            .expect("continuous-kanji suffix reached");
        assert!(continuous.highlights().iter().any(|highlight| {
            highlight.field_id().as_str() == NAME_FIELD
                && highlight.byte_range().start >= "記".repeat(170).len()
        }));
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new(&continuous_other))
        );

        queue.shutdown().expect("reading worker shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn dictionary_free_search_finds_the_tail_of_a_long_parent() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let parent = format!("今回{}消化器内科", "x".repeat(520));
        let other = format!("今回{}消化器外科", "x".repeat(520));
        let target_path = format!("{parent}/notes.txt");
        let other_path = format!("{other}/notes.txt");
        let mut paths = vec![PathBuf::from(&target_path), PathBuf::from(&other_path)];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("originals and tickets");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let revision = engine.set_query("shoukakinaika").expect("parent query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let target = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new(&target_path))
            .expect("long parent found");
        assert!(
            target
                .evidence()
                .iter()
                .any(|evidence| evidence.field_id().as_str() == PARENT_FIELD)
        );
        let tail_start = "今回".len() + 520;
        assert!(target.highlights().iter().any(|highlight| {
            highlight.field_id().as_str() == PARENT_FIELD
                && highlight.byte_range().start >= tail_start
        }));
        let projected = Candidate::from_result(target).expect("path projection");
        assert!(
            projected
                .highlight_ranges
                .iter()
                .any(|range| range.start >= tail_start)
        );
        assert!(
            !snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new(&other_path))
        );

        queue.shutdown().expect("reading worker shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn reading_ticket_completion_reports_long_name_selection_limits() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let shared = Arc::new(Shared::new());
        let (ticket_tx, ticket_rx) = mpsc::channel();
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let reading_source = source.clone();
        let reading_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            run_reading_tickets(
                reading_source,
                reading_shared,
                ticket_rx,
                repaint_tx,
                reading::JapaneseReadingProvider::new,
                reading::JapaneseReadingProvider::selection_diagnostics,
            );
        });
        let name = format!("今回{}消化器内科.txt", "x".repeat(520));
        apply_discovery_batch(
            &source,
            &mut vec![PathBuf::from(name)],
            ReadingSink::Tickets(&ticket_tx, &shared),
            None,
        )
        .expect("register long name");
        drop(ticket_tx);
        worker.join().expect("reading worker");

        let state = shared.lock();
        let reading = &state.reading;
        assert_eq!(reading.status, ReadingStatus::Ready);
        assert_eq!(reading.selection.long_field_values, 2);
        assert!(reading.selection.field_regions_limited > 0);
        assert!(reading.selection.representations_omitted > 0);
        drop(state);
        assert!(shared.render("").contains("readings limited:"));
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn a_dense_stem_keeps_its_readings_when_name_and_parent_are_enriched() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let path = "消化器内科/消化器内科東京都庁山田太郎心不全桜町.txt";
        let mut paths = vec![PathBuf::from(path)];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("original and reading ticket");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        assert!(matches!(
            queue.shutdown_report().expect("reading completion"),
            RepresentationState::Ready { .. }
        ));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let revision = engine.set_query("zzzz").expect("diagnostic query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let id = ItemId::new(source.id().clone(), path);
        let diagnostic = engine
            .diagnose_candidate(&id, revision)
            .expect("enriched candidate diagnostic");
        assert_eq!(diagnostic.representation_kinds.len(), 14);
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn mixed_reading_matches_known_words_around_unknown_han_without_claiming_full_reading() {
        let engine = Engine::new_indexed(cli_engine_config(), RomanKanaExpander::standard())
            .expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let provider = reading::JapaneseReadingProvider::new().expect("IPADIC");
        let queue = EnrichmentQueue::new(source.clone(), provider).expect("reading worker");
        let mut paths = vec![
            PathBuf::from("今回𪚥内科.txt"),
            PathBuf::from("今回𪚢内科.txt"),
        ];
        apply_discovery_batch(&source, &mut paths, ReadingSink::Queue(&queue), None)
            .expect("original and ticket");
        assert!(queue.flush(Duration::from_secs(2)).expect("reading flush"));
        source
            .set_state(SourceState::Ready)
            .expect("discovery ready");

        let revision = engine
            .set_query("konkai𪚥naika")
            .expect("mixed romaji query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert!(
            snapshot
                .results()
                .iter()
                .all(|result| { result.item_id().key() != OsStr::new("今回𪚢内科.txt") })
        );
        let target_id = ItemId::new(source.id().clone(), "今回𪚥内科.txt");
        assert_eq!(
            engine
                .diagnose_candidate(&target_id, revision)
                .expect("indexed target diagnostic")
                .priority_at_query_start,
            Some(true)
        );
        let target = snapshot
            .results()
            .iter()
            .find(|result| result.item_id().key() == OsStr::new("今回𪚥内科.txt"))
            .unwrap_or_else(|| {
                let id = ItemId::new(source.id().clone(), "今回𪚥内科.txt");
                panic!(
                    "mixed reading target: {:?}",
                    engine
                        .diagnose_candidate(&id, revision)
                        .expect("target diagnostic")
                )
            });
        assert!(
            target.evidence().iter().any(|evidence| {
                matches!(
                    evidence.representation_kind(),
                    Some(
                        kasane_engine::RepresentationKind::ReadingMixed
                            | kasane_engine::RepresentationKind::ReadingMixedRomaji
                    )
                ) && evidence.quality() == kasane_engine::MatchQuality::MixedReading
                    && evidence.original_ranges().len() == 1
                    && evidence.original_ranges()[0] == (0.."今回𪚥内科".len())
            }),
            "mixed match evidence: {:?}",
            target.evidence()
        );

        let kana_revision = engine
            .set_query("こんかい𪚥ないか")
            .expect("mixed kana query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == kana_revision
                    && snapshot.coverage() == Coverage::Complete
                    && snapshot
                        .results()
                        .iter()
                        .any(|result| result.item_id().key() == OsStr::new("今回𪚥内科.txt"))
            })
        });
        let kana_snapshot = engine.latest_snapshot().expect("kana snapshot");
        assert!(kana_snapshot.results().iter().any(|result| {
            result.evidence().iter().any(|evidence| {
                evidence.representation_kind()
                    == Some(kasane_engine::RepresentationKind::ReadingMixed)
                    && evidence.quality() == kasane_engine::MatchQuality::MixedReading
            })
        }));

        let wrong_revision = engine
            .set_query("konkai別naika")
            .expect("different unknown span");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == wrong_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("snapshot")
                .results()
                .is_empty()
        );
        source.remove("今回𪚥内科.txt").expect("remove target");
        let deleted_revision = engine
            .set_query("konkai𪚥naika")
            .expect("query after deletion");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == deleted_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("after deletion")
                .results()
                .is_empty()
        );
        queue.shutdown().expect("reading worker shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn latest_query_completes_after_discovery_is_ready() {
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .upsert(Item::new("readme").field(PATH_FIELD, "README.md"))
            .expect("file");
        source.set_state(SourceState::Ready).expect("ready");
        let shared = Arc::new(Shared::new());
        shared.publish_discovery_ready(1, DiscoveryStats::default());
        let worker_engine = engine.clone();
        let worker_shared = Arc::clone(&shared);
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            search_loop(worker_engine, worker_shared, repaint_tx);
        });

        shared.observe_input("r");
        wait_until(|| matches!(shared.lock().view.status, SearchStatus::Complete));
        shared.observe_input("rm");
        shared.observe_input("rmd");
        wait_until(|| {
            let state = shared.lock();
            state.view.query == "rmd" && matches!(state.view.status, SearchStatus::Complete)
        });

        shared.stop();
        worker.join().expect("search worker");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn pending_n_results_are_replaced_after_the_next_input_event() {
        let engine = Engine::new(cli_engine_config(), RomanKanaExpander::standard())
            .expect("dictionary-free engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(file_item(PathBuf::from("かん.txt")))
                    .upsert(file_item(PathBuf::from("かに.txt"))),
            )
            .expect("files");
        source.set_state(SourceState::Ready).expect("ready");
        let shared = Arc::new(Shared::new());
        shared.publish_discovery_ready(2, DiscoveryStats::default());
        let worker_engine = engine.clone();
        let worker_shared = Arc::clone(&shared);
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || search_loop(worker_engine, worker_shared, repaint_tx));

        shared.observe_input("kan");
        wait_until(|| {
            let state = shared.lock();
            state.view.query == "kan"
                && matches!(state.view.status, SearchStatus::Complete)
                && state
                    .view
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == Path::new("かん.txt"))
                && state
                    .view
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == Path::new("かに.txt"))
        });

        shared.observe_input("kani");
        wait_until(|| {
            let state = shared.lock();
            state.view.query == "kani"
                && matches!(state.view.status, SearchStatus::Complete)
                && state.view.candidates.len() == 1
                && state.view.candidates[0].path == Path::new("かに.txt")
        });
        assert!(!shared.render("kani").contains("かん.txt"));

        shared.stop();
        worker.join().expect("search worker");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn stale_results_do_not_replace_the_current_query() {
        let shared = Shared::new();
        shared.observe_input("old");
        let old = shared.take_request().expect("old request");
        shared.observe_input("new");

        assert!(!shared.publish_error(&old, "stale".to_owned()));
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert!(!shared.publish_snapshot(&old, &snapshot));
        engine.shutdown().expect("engine shutdown");
        let state = shared.lock();
        assert_eq!(state.view.query, "new");
        assert_eq!(state.view.status, SearchStatus::Searching);
    }

    #[test]
    fn selection_changes_only_for_the_current_query() {
        let shared = Shared::new();
        shared.observe_input("query");
        {
            let mut state = shared.lock();
            state.view.candidates = vec![
                Candidate {
                    key: OsString::from("a"),
                    path: PathBuf::from("alpha"),
                    display_path: "alpha".to_owned(),
                    highlight_ranges: Vec::new(),
                    match_annotation: None,
                },
                Candidate {
                    key: OsString::from("b"),
                    path: PathBuf::from("beta"),
                    display_path: "beta".to_owned(),
                    highlight_ranges: Vec::new(),
                    match_annotation: None,
                },
            ];
            state.view.status = SearchStatus::Complete;
        }

        shared.move_selection("stale", Direction::Next);
        assert_eq!(
            shared.selected_path("query").as_deref(),
            Some(Path::new("alpha"))
        );
        shared.move_selection("query", Direction::Next);
        assert_eq!(
            shared.selected_path("query").as_deref(),
            Some(Path::new("beta"))
        );
    }

    #[test]
    fn scrolling_publishes_more_results_and_keeps_a_selection_below_the_first_page() {
        let engine = Engine::new_indexed(cli_engine_config(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let batch = (0..55).fold(Batch::new(), |batch, index| {
            let stem = format!("project-{index:03}");
            let path = format!("{stem}.txt");
            batch.upsert(
                Item::new(path.clone())
                    .field(STEM_FIELD, stem)
                    .field(PATH_FIELD, path),
            )
        });
        source.apply_batch(batch).expect("files");
        source.set_state(SourceState::Ready).expect("source ready");
        let shared = Arc::new(Shared::new());
        {
            let mut state = shared.lock();
            state.discovery.status = DiscoveryStatus::Ready;
            state.reading.status = ReadingStatus::Ready;
        }
        let (repaint_tx, _repaint_rx) = mpsc::sync_channel(1);
        let worker_engine = engine.clone();
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            search_loop(worker_engine, worker_shared, repaint_tx);
        });
        shared.observe_input("project");
        wait_until(|| {
            let state = shared.lock();
            state.view.status == SearchStatus::Complete
                && state.view.matched_items == 55
                && state.view.candidates.len() == INITIAL_RESULT_LIMIT
        });

        for _ in 0..10 {
            shared.move_selection("project", Direction::Next);
        }
        let eleventh = shared.selected_path("project").expect("rank 11 path");
        assert_eq!(shared.lock().view.selected, 10);
        let rendered = shared
            .render("project")
            .replace(MATCH_STYLE, "")
            .replace(RESET_STYLE, "");
        assert!(rendered.contains(&format!("> {}", eleventh.display())));
        assert_eq!(rendered.matches(".txt").count(), DISPLAY_LIMIT);

        for _ in 0..5 {
            shared.move_selection("project", Direction::Next);
        }
        wait_until(|| shared.lock().view.candidates.len() >= 30);
        for _ in 0..5 {
            shared.move_selection("project", Direction::Next);
        }
        let selected = shared.selected_path("project").expect("selected path");
        assert_eq!(shared.lock().view.selected, 20);

        let update = source
            .upsert(
                Item::new("project.txt")
                    .field(STEM_FIELD, "project")
                    .field(PATH_FIELD, "project.txt"),
            )
            .expect("new exact item");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.store_revision() >= update.store_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("updated snapshot");
        let request = SearchRequest {
            generation: shared.lock().generation,
            query: "project".to_owned(),
        };
        assert!(shared.publish_snapshot(&request, &snapshot));
        assert_eq!(shared.selected_path("project"), Some(selected.clone()));
        assert_eq!(shared.lock().view.selected, 21);

        shared.observe_input("project-");
        wait_until(|| {
            let state = shared.lock();
            state.view.query == "project-"
                && state.view.status == SearchStatus::Complete
                && state
                    .view
                    .candidates
                    .get(state.view.selected)
                    .is_some_and(|candidate| candidate.path == selected)
        });
        assert_eq!(shared.selected_path("project-"), Some(selected.clone()));
        let removal = source
            .remove(selected.clone().into_os_string())
            .expect("remove selected file");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.store_revision() >= removal.store_revision
                    && snapshot.coverage() == Coverage::Complete
            })
        });
        let request = SearchRequest {
            generation: shared.lock().generation,
            query: "project-".to_owned(),
        };
        let snapshot = engine.latest_snapshot().expect("removed snapshot");
        assert!(shared.publish_snapshot(&request, &snapshot));
        assert_eq!(shared.selected_path("project-"), None);
        shared.move_selection("project-", Direction::Next);
        let next = shared
            .selected_path("project-")
            .expect("explicitly selected next file");
        assert_ne!(next, selected);
        shared.stop();
        worker.join().expect("search worker");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn selection_id_survives_a_query_extension_while_results_refresh() {
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(Item::new("a.rs").field(PATH_FIELD, "a.rs"))
                    .upsert(Item::new("bar.rs").field(PATH_FIELD, "bar.rs")),
            )
            .expect("candidates");
        let shared = Shared::new();
        shared.observe_input("r");
        let initial = shared.take_request().expect("request");
        let revision = engine.set_query("r").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert!(shared.publish_snapshot(&initial, &snapshot));
        // The user explicitly selects bar.rs before extending the query.
        {
            let mut state = shared.lock();
            state.view.candidates = vec![
                Candidate {
                    key: OsString::from("a.rs"),
                    path: PathBuf::from("a.rs"),
                    display_path: "a.rs".to_owned(),
                    highlight_ranges: Vec::new(),
                    match_annotation: None,
                },
                Candidate {
                    key: OsString::from("bar.rs"),
                    path: PathBuf::from("bar.rs"),
                    display_path: "bar.rs".to_owned(),
                    highlight_ranges: Vec::new(),
                    match_annotation: None,
                },
            ];
            state.view.selected = 1;
        }
        shared.observe_input("rs");
        let next = shared.take_request().expect("extended request");
        assert_eq!(
            shared.lock().selected_key.as_deref(),
            Some(OsStr::new("bar.rs"))
        );
        let revision = engine.set_query("rs").expect("extended query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert!(shared.publish_snapshot(&next, &snapshot));
        assert!(
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == OsStr::new("bar.rs"))
        );
        assert_eq!(
            shared.selected_path("rs").as_deref(),
            Some(Path::new("bar.rs"))
        );
        engine.shutdown().expect("shutdown");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_and_control_filenames_keep_distinct_native_ids() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let root = temporary_directory("native-filename");
        let invalid = OsString::from_vec(b"name-\xff.jpg".to_vec());
        let control = OsString::from_vec(b"line\nname.jpg".to_vec());
        // Some native filesystems reject invalid UTF-8 before read_dir can see
        // it. Register the same native key directly in that environment.
        let invalid_created = fs::write(root.join(&invalid), "one").is_ok();
        fs::write(root.join(&control), "two").expect("control filename");
        let mut paths = Vec::new();
        let stats = walk_files(
            &root,
            || false,
            |path| {
                paths.push(path);
                true
            },
            None,
        )
        .expect("native file walk");
        assert_eq!(stats, DiscoveryStats::default());
        if invalid_created {
            assert!(
                paths
                    .iter()
                    .any(|path| path.as_os_str().as_bytes() == invalid.as_bytes())
            );
        } else {
            paths.push(PathBuf::from(&invalid));
        }
        assert!(
            paths
                .iter()
                .any(|path| path.as_os_str().as_bytes() == control.as_bytes())
        );
        let escaped = escape_display_text(&Path::new(&control).to_string_lossy());
        assert_eq!(escaped, "line\\nname.jpg");
        assert_eq!(escape_display_text("たみっち.jpg"), "たみっち.jpg");

        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source(SOURCE_ID).expect("source");
        let mut native = paths;
        apply_discovery_batch(&source, &mut native, ReadingSink::None, None)
            .expect("register native names");
        let revision = engine.set_query("name").expect("query");
        wait_until(|| {
            engine.latest_snapshot().is_ok_and(|snapshot| {
                snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete
            })
        });
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let keys = snapshot
            .results()
            .iter()
            .map(|result| result.item_id().key().as_bytes())
            .collect::<Vec<_>>();
        assert!(keys.contains(&invalid.as_bytes()));
        assert!(keys.contains(&control.as_bytes()));
        engine.shutdown().expect("shutdown");
        fs::remove_dir_all(root).expect("cleanup");
    }

    fn temporary_directory(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path =
            env::temp_dir().join(format!("kasane-cli-{label}-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).expect("temporary directory");
        path
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < deadline, "condition timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
