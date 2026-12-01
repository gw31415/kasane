use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TryRecvError, TrySendError, bounded,
    select_biased,
};
use thiserror::Error;

use crate::align::{Cancellation, ScoreScratch};
use crate::index::CandidateIndex;
use crate::japanese::JapaneseExpander;
use crate::model::{
    ApplyAck, Batch, Coverage, EngineConfig, InterpretationKind, Item, ItemId, ItemRevision,
    Limitation, MAX_REPRESENTATIONS_PER_ITEM, MemoryDiagnostics, ProducerEpoch, QueryRevision,
    ReplaceMode, RepresentationState, Score, SearchDiagnostics, SearchProfile, SearchResult,
    SessionId, Snapshot, SnapshotData, SnapshotSequence, SourceId, SourceState, StoreRevision,
};
use crate::normalize::prepare;
use crate::query::{CompileError, QueryCompiler, QueryProgram, TermMatch};
use crate::rank::{
    ProbeSurface, RankError, probe_item_terms, score_item_cancellable, trace_result_cancellable,
};
use crate::representation::{
    CandidateText, RepresentationError, RepresentationInput, RepresentationKind,
    RepresentationLimits,
};
use crate::store::{
    ItemChunks, PreparedItem, PreparedRepresentation, Store, StoreChange, StoreError,
};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EngineError {
    #[error("engine is shut down")]
    Closed,
    #[error("engine command queue is disconnected")]
    Disconnected,
    #[error("engine state lock is poisoned")]
    Poisoned,
    #[error("engine did not shut down before the timeout")]
    ShutdownTimeout,
    #[error(transparent)]
    Compile(#[from] CompileError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Representation(#[from] RepresentationError),
    #[error("search worker failed: {0}")]
    Worker(String),
    #[error(
        "query revision {requested} is stale or superseded (coordinator revision: {current:?})"
    )]
    StaleQueryRevision {
        requested: QueryRevision,
        current: Option<QueryRevision>,
    },
    #[error("counterfactual candidate is not registered")]
    CounterfactualCandidateMissing,
    #[error("counterfactual candidate has not been evaluated for its current version")]
    CounterfactualEvaluationPending,
    #[error("counterfactual needs a proposed query or representation")]
    CounterfactualHypothesisMissing,
    #[error("counterfactual query has no searchable term")]
    CounterfactualQueryEmpty,
    #[error("counterfactual representation has no current original field value")]
    CounterfactualOriginMissing,
    #[error("candidate already has the maximum number of representations")]
    CounterfactualRepresentationLimit,
}

/// The cached result of scoring one visible candidate under the active query plan.
/// An unmatched result is not proof that the user's intended reading is known.
/// `NotRegistered` means absent from the visible Store; discovery, deletion,
/// and Atomic staging require source-event context to distinguish.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CandidateEvaluation {
    NotRegistered,
    Pending,
    Unmatched,
    Matched { score: Score, rank: Option<usize> },
    Error(Limitation),
}

/// Which kind of candidate value won one AND term's on-demand matcher probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CandidateSurface {
    Original,
    Representation(RepresentationKind),
}

/// Matcher result for one AND term. The optional interpretation is `None` for
/// a bounded romaji typing correction, reported by `typing_correction`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CandidateTermOutcome {
    Unmatched,
    Matched {
        surface: CandidateSurface,
        interpretation: Option<InterpretationKind>,
        typing_correction: bool,
        cost: u32,
    },
    Error(Limitation),
}

/// An AND term's exact matching mode and result against one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CandidateTermDiagnostic {
    pub match_kind: TermMatch,
    pub outcome: CandidateTermOutcome,
}

/// Caller-supplied alternatives for a non-mutating, one-candidate 2x2 probe.
/// The original query and candidate are always retained as the baseline.
/// Neither alternative is inferred from the file name or user intent.
#[derive(Debug, Clone, Default)]
pub struct CandidateCounterfactual {
    proposed_query: Option<String>,
    proposed_representation: Option<RepresentationInput>,
}

impl CandidateCounterfactual {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn query(mut self, query: impl Into<String>) -> Self {
        self.proposed_query = Some(query.into());
        self
    }

    #[must_use]
    pub fn representation(mut self, representation: RepresentationInput) -> Self {
        self.proposed_representation = Some(representation);
        self
    }
}

/// Result of scoring one counterfactual cell with the current matcher.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CandidateProbeOutcome {
    Unmatched,
    Matched(Score),
    Error(Limitation),
}

/// Matcher reachability with original/proposed query and candidate surface.
/// `candidate_only`, `query_only`, and `joint` are `None` when the caller did
/// not provide the corresponding alternative. A successful cell shows that
/// the supplied change suffices inside this matcher; it does not certify a
/// correct reading or that a provider can register that representation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CandidateCounterfactualDiagnostic {
    pub query_revision: QueryRevision,
    pub store_revision: StoreRevision,
    pub item_revision: ItemRevision,
    pub dictionary_generation: u64,
    pub baseline: CandidateProbeOutcome,
    pub candidate_only: Option<CandidateProbeOutcome>,
    pub query_only: Option<CandidateProbeOutcome>,
    pub joint: Option<CandidateProbeOutcome>,
}

/// Coordinator-observed times for one explicitly watched candidate, measured
/// from the active query start. Scheduling means placement in the coordinator
/// job backlog; it is not the worker's exact scoring time or a terminal frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CandidateTiming {
    /// Item version to which all nonempty times below refer.
    pub item_revision: Option<ItemRevision>,
    /// End of the initial scheduling pass, if this item existed at query start.
    pub initial_scheduled: Option<Duration>,
    /// After its priority jobs were placed in the coordinator backlog.
    pub priority_scheduled: Option<Duration>,
    /// After a same-query addition or update was placed in the backlog.
    pub update_scheduled: Option<Duration>,
    /// After the worker event was accepted into the current evaluation cache.
    pub evaluation_received: Option<Duration>,
    /// After the first result Snapshot containing this item was swapped in.
    pub first_snapshot: Option<Duration>,
}

/// On-demand evidence for locating a labelled candidate's search loss stage.
/// `rank` is exact only after every current item has been scored without error.
/// `displayed_rank` refers to the latest published Snapshot only when
/// `snapshot_current` is true. This diagnostic walks the query graph and,
/// when needed, the index and cache; it should not run on every keystroke.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CandidateDiagnostic {
    pub query_revision: QueryRevision,
    pub store_revision: StoreRevision,
    pub item_revision: Option<ItemRevision>,
    pub source_state: Option<SourceState>,
    pub representation_state: Option<RepresentationState>,
    pub representation_kinds: Vec<RepresentationKind>,
    /// Retained query interpretation kinds per AND term, in input order. These
    /// kinds do not reveal the full graph paths or why an alignment failed.
    pub query_interpretations: Vec<Vec<InterpretationKind>>,
    /// On-demand rechecks of all AND terms against the current item. The normal
    /// scorer stops at its first unmatched term, while this probe continues.
    /// Empty for an absent or not-yet-evaluated candidate. A term's `Unmatched`
    /// means no path in the retained model reached this candidate; it does not
    /// identify the user's intended missing reading or rule.
    pub term_evaluations: Vec<CandidateTermDiagnostic>,
    /// Whether the item entered the indexed priority batch at query start.
    /// `None` means full-scan mode or a Store change after query start, when
    /// reconstructing the old index selection would be unsafe. Indexed search
    /// still scans all items.
    pub priority_at_query_start: Option<bool>,
    pub priority_snapshot_revision: Option<StoreRevision>,
    /// Present only for the single candidate selected with
    /// `Engine::watch_candidate_timing` before this query. Measurements for an
    /// older item revision are not returned as current candidate evidence.
    pub timing: Option<CandidateTiming>,
    pub evaluation: CandidateEvaluation,
    pub snapshot_current: bool,
    pub snapshot_coverage: Coverage,
    pub displayed_rank: Option<usize>,
    pub limitations: Vec<Limitation>,
}

/// Per-query options of [`Engine::set_query_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct QueryOptions {
    /// Keep whitespace in the term instead of splitting AND terms.
    pub single_term: bool,
    /// Highlight every non-overlapping occurrence of each term in the text
    /// its best match is in, like the `g` flag of a regular expression,
    /// instead of the best match only. Ranking and results do not change;
    /// highlighting costs more, so a filter that only lists results can
    /// leave it off.
    pub all_occurrences: bool,
}

impl QueryOptions {
    #[must_use]
    pub const fn single_term(mut self, enabled: bool) -> Self {
        self.single_term = enabled;
        self
    }

    #[must_use]
    pub const fn all_occurrences(mut self, enabled: bool) -> Self {
        self.all_occurrences = enabled;
        self
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

struct EngineInner {
    commands: Sender<Command>,
    controls: Sender<Control>,
    latest: Arc<RwLock<Arc<SnapshotData>>>,
    query_requests: Arc<AtomicU64>,
    closed: AtomicBool,
    coordinator: Mutex<Option<JoinHandle<()>>>,
    shutdown_timeout: Duration,
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInner")
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.controls.try_send(Control::Shutdown { reply: None });
        }
        // Never join in Drop: a full command queue cannot accept Shutdown until
        // this sender is dropped. Explicit `shutdown` performs the bounded join.
    }
}

impl Engine {
    pub fn new<E>(config: EngineConfig, expander: E) -> Result<Self, EngineError>
    where
        E: JapaneseExpander,
    {
        Self::new_with_index_mode(config, expander, false)
    }

    /// Prioritizes indexed candidates before completing the same full scan.
    pub fn new_indexed<E>(config: EngineConfig, expander: E) -> Result<Self, EngineError>
    where
        E: JapaneseExpander,
    {
        Self::new_with_index_mode(config, expander, true)
    }

    fn new_with_index_mode<E>(
        config: EngineConfig,
        expander: E,
        indexed: bool,
    ) -> Result<Self, EngineError>
    where
        E: JapaneseExpander,
    {
        let initial = Arc::new(SnapshotData {
            session_id: SessionId::new(1),
            query_revision: QueryRevision::new(0),
            store_revision: StoreRevision::new(0),
            sequence: SnapshotSequence::new(0),
            results: Vec::new(),
            known_items: 0,
            evaluated_items: 0,
            matched_items: 0,
            coverage: Coverage::Complete,
            source_states: Vec::new(),
            representation_states: Vec::new(),
            limitations: Vec::new(),
            versions: crate::model::VersionStamp::new(StoreRevision::new(0), 0)
                .with_candidate_index(u64::from(indexed)),
            diagnostics: SearchDiagnostics::default(),
        });
        let latest = Arc::new(RwLock::new(initial));
        let query_requests = Arc::new(AtomicU64::new(0));
        let (commands_tx, commands_rx) = bounded(config.command_capacity.get());
        let (controls_tx, controls_rx) = bounded(1);
        let compiler = QueryCompiler::new(expander)
            .normalization(config.normalization)
            .costs(config.profile.costs())
            .limits(config.query_limits);
        let coordinator_latest = Arc::clone(&latest);
        let coordinator_query_requests = Arc::clone(&query_requests);
        let shutdown_timeout = config.shutdown_timeout;
        let coordinator = thread::Builder::new()
            .name("kasane-coordinator".to_owned())
            .spawn(move || {
                Coordinator::new(
                    commands_rx,
                    controls_rx,
                    coordinator_latest,
                    coordinator_query_requests,
                    compiler,
                    config,
                    indexed,
                )
                .run();
            })
            .map_err(|error| EngineError::Worker(error.to_string()))?;
        Ok(Self {
            inner: Arc::new(EngineInner {
                commands: commands_tx,
                controls: controls_tx,
                latest,
                query_requests,
                closed: AtomicBool::new(false),
                coordinator: Mutex::new(Some(coordinator)),
                shutdown_timeout,
            }),
        })
    }

    pub fn create_source(&self, id: impl Into<Arc<str>>) -> Result<Source, EngineError> {
        let id = SourceId::new(id);
        let epoch = self.request(|reply| Command::CreateSource {
            id: id.clone(),
            reply,
        })?;
        Ok(Source {
            engine: self.clone(),
            id,
            epoch: Arc::new(AtomicU64::new(epoch.get())),
        })
    }

    pub fn set_query(&self, query: impl Into<String>) -> Result<QueryRevision, EngineError> {
        self.submit_query(query)?.wait()
    }

    /// Enqueues a query in caller order without waiting for compilation.
    ///
    /// Submitting a newer query immediately marks older compilation and search
    /// work as superseded. [`PendingQuery::wait`] can be moved to a blocking
    /// task or a dedicated response thread.
    pub fn submit_query(&self, query: impl Into<String>) -> Result<PendingQuery, EngineError> {
        self.submit_query_inner(query.into(), false)
    }

    pub fn set_single_term(&self, query: impl Into<String>) -> Result<QueryRevision, EngineError> {
        self.submit_single_term(query)?.wait()
    }

    /// Enqueues one structured term without splitting it on whitespace.
    pub fn submit_single_term(
        &self,
        query: impl Into<String>,
    ) -> Result<PendingQuery, EngineError> {
        self.submit_query_inner(query.into(), true)
    }

    /// Sets a query with per-query options and waits until it is compiled.
    pub fn set_query_with(
        &self,
        query: impl Into<String>,
        options: QueryOptions,
    ) -> Result<QueryRevision, EngineError> {
        self.submit_query_with(query, options)?.wait()
    }

    /// Enqueues a query with per-query options without waiting.
    pub fn submit_query_with(
        &self,
        query: impl Into<String>,
        options: QueryOptions,
    ) -> Result<PendingQuery, EngineError> {
        let request = self.supersede_query()?;
        let query = query.into();
        let reply = self.submit(|reply| Command::SetQuery {
            query,
            options,
            request,
            reply,
        })?;
        Ok(PendingQuery { reply })
    }

    fn submit_query_inner(
        &self,
        query: String,
        single_term: bool,
    ) -> Result<PendingQuery, EngineError> {
        self.submit_query_with(
            query,
            QueryOptions {
                single_term,
                ..QueryOptions::default()
            },
        )
    }

    /// Serialize request invalidation with the last snapshot assignment. A
    /// publisher holding the same lock rechecks the request before writing.
    fn supersede_query(&self) -> Result<u64, EngineError> {
        let _publication = self
            .inner
            .latest
            .write()
            .map_err(|_| EngineError::Poisoned)?;
        Ok(self
            .inner
            .query_requests
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1))
    }

    /// Replaces the Japanese expansion backend and recompiles the active
    /// query before committing the new dictionary generation.
    pub fn replace_japanese_expander<E>(
        &self,
        expander: E,
    ) -> Result<Option<QueryRevision>, EngineError>
    where
        E: JapaneseExpander,
    {
        let request = self.supersede_query()?;
        self.request(|reply| Command::ReplaceJapaneseExpander {
            expander: Arc::new(expander),
            request,
            reply,
        })
    }

    pub fn latest_snapshot(&self) -> Result<Snapshot, EngineError> {
        let snapshot = self
            .inner
            .latest
            .read()
            .map_err(|_| EngineError::Poisoned)?;
        Ok(Snapshot(Arc::clone(&snapshot)))
    }

    /// Changes how many ranked results the next Snapshot retains. The query
    /// and evaluated cache stay in place; expanding the limit only traces
    /// newly displayed candidates.
    pub fn set_result_limit(&self, limit: NonZeroUsize) -> Result<(), EngineError> {
        self.request(|reply| Command::SetResultLimit { limit, reply })
    }

    /// Walks current coordinator structures on demand. This is a retained
    /// payload subtotal, rather than an RSS or allocator-heap measurement.
    pub fn memory_diagnostics(&self) -> Result<MemoryDiagnostics, EngineError> {
        self.request(|reply| Command::MemoryDiagnostics { reply })
    }

    /// Inspects one candidate against a specific active query generation.
    /// The coordinator performs this read serially with corpus updates.
    pub fn diagnose_candidate(
        &self,
        id: &ItemId,
        query_revision: QueryRevision,
    ) -> Result<CandidateDiagnostic, EngineError> {
        let id = id.clone();
        self.request(|reply| Command::DiagnoseCandidate {
            id,
            query_revision,
            reply,
        })
    }

    /// Records queue, cache-arrival, and first-Snapshot times for one item.
    /// Call before submitting a query to observe its initial priority batch.
    /// `None` disables the watch. Unwatched searches retain no candidate timing.
    pub fn watch_candidate_timing(&self, id: Option<&ItemId>) -> Result<(), EngineError> {
        self.request(|reply| Command::WatchCandidateTiming {
            id: id.cloned(),
            reply,
        })
    }

    /// Re-scores one evaluated candidate under caller-supplied alternatives
    /// without changing the Store, query generation, worker cache, or Snapshot.
    /// This may compile a query and clone one item; use it only for diagnosis.
    pub fn diagnose_candidate_counterfactual(
        &self,
        id: &ItemId,
        query_revision: QueryRevision,
        hypothesis: CandidateCounterfactual,
    ) -> Result<CandidateCounterfactualDiagnostic, EngineError> {
        let id = id.clone();
        self.request(|reply| Command::DiagnoseCandidateCounterfactual {
            id,
            query_revision,
            hypothesis,
            reply,
        })
    }

    pub fn subscribe(&self) -> Result<Subscription, EngineError> {
        let (notifications_tx, notifications_rx) = bounded(1);
        self.request(|reply| Command::Subscribe {
            notifications: notifications_tx,
            reply,
        })?;
        Ok(Subscription {
            engine: self.clone(),
            notifications: notifications_rx,
        })
    }

    pub fn validate_item(&self, id: &ItemId, revision: ItemRevision) -> Result<bool, EngineError> {
        let id = id.clone();
        self.request(|reply| Command::Validate {
            id,
            revision,
            reply,
        })
    }

    /// Validate a group of revision tickets in one writer request so a
    /// reading dispatcher does not wait on the coordinator once per item.
    pub fn validate_items(
        &self,
        tickets: &[(&ItemId, ItemRevision)],
    ) -> Result<Vec<bool>, EngineError> {
        let items = tickets
            .iter()
            .map(|(id, revision)| ((*id).clone(), *revision))
            .collect();
        self.request(|reply| Command::ValidateBatch { items, reply })
    }

    pub fn shutdown(&self) -> Result<(), EngineError> {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (reply_tx, reply_rx) = bounded(1);
        let started = Instant::now();
        match self.inner.controls.send_timeout(
            Control::Shutdown {
                reply: Some(reply_tx),
            },
            self.inner.shutdown_timeout,
        ) {
            Ok(()) => {}
            Err(SendTimeoutError::Timeout(_)) => return Err(EngineError::ShutdownTimeout),
            Err(SendTimeoutError::Disconnected(_)) => return Err(EngineError::Disconnected),
        }
        let remaining = self
            .inner
            .shutdown_timeout
            .saturating_sub(started.elapsed());
        match reply_rx.recv_timeout(remaining) {
            Ok(result) => result?,
            Err(RecvTimeoutError::Timeout) => return Err(EngineError::ShutdownTimeout),
            Err(RecvTimeoutError::Disconnected) => return Err(EngineError::Disconnected),
        }
        let mut coordinator = self
            .inner
            .coordinator
            .lock()
            .map_err(|_| EngineError::Poisoned)?;
        if let Some(handle) = coordinator.take() {
            handle
                .join()
                .map_err(|_| EngineError::Worker("coordinator panicked".to_owned()))?;
        }
        Ok(())
    }

    fn request<T>(
        &self,
        make: impl FnOnce(Sender<Result<T, EngineError>>) -> Command,
    ) -> Result<T, EngineError> {
        self.submit(make)?
            .recv()
            .map_err(|_| EngineError::Disconnected)?
    }

    fn submit<T>(
        &self,
        make: impl FnOnce(Sender<Result<T, EngineError>>) -> Command,
    ) -> Result<Receiver<Result<T, EngineError>>, EngineError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::Closed);
        }
        let (reply_tx, reply_rx) = bounded(1);
        self.inner
            .commands
            .send(make(reply_tx))
            .map_err(|_| EngineError::Disconnected)?;
        Ok(reply_rx)
    }
}

#[derive(Debug)]
pub struct PendingQuery {
    reply: Receiver<Result<QueryRevision, EngineError>>,
}

impl PendingQuery {
    /// Waits for compilation and publication of the query's initial Snapshot.
    /// Dropping this handle only discards the reply; submitting a newer query
    /// is the operation that supersedes work already accepted by the Engine.
    pub fn wait(self) -> Result<QueryRevision, EngineError> {
        self.reply.recv().map_err(|_| EngineError::Disconnected)?
    }

    pub fn try_recv(&self) -> Result<Option<QueryRevision>, EngineError> {
        match self.reply.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(EngineError::Disconnected),
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<QueryRevision>, EngineError> {
        match self.reply.recv_timeout(timeout) {
            Ok(result) => result.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(EngineError::Disconnected),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Source {
    engine: Engine,
    id: SourceId,
    epoch: Arc<AtomicU64>,
}

impl Source {
    #[must_use]
    pub fn id(&self) -> &SourceId {
        &self.id
    }

    #[must_use]
    pub fn producer(&self) -> Producer {
        Producer {
            engine: self.engine.clone(),
            source: self.id.clone(),
            epoch: ProducerEpoch::new(self.epoch.load(Ordering::Acquire)),
        }
    }

    pub fn advance_epoch(&self) -> Result<Producer, EngineError> {
        let source = self.id.clone();
        let epoch = self
            .engine
            .request(|reply| Command::AdvanceEpoch { source, reply })?;
        self.epoch.fetch_max(epoch.get(), Ordering::AcqRel);
        Ok(Producer {
            engine: self.engine.clone(),
            source: self.id.clone(),
            epoch,
        })
    }

    pub fn upsert(&self, item: Item) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().upsert(item))
    }

    pub fn upsert_with_item_revision(
        &self,
        item: Item,
    ) -> Result<(ApplyAck, ItemRevision), EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine.request(|reply| Command::UpsertWithRevision {
            source,
            epoch,
            item,
            reply,
        })
    }

    pub fn upsert_representations_if_current(
        &self,
        id: &ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
        provider: &crate::representation::ProviderIdentity,
        representations: Vec<crate::representation::RepresentationInput>,
    ) -> Result<bool, EngineError> {
        self.engine
            .request(|reply| Command::UpsertRepresentationsIfCurrent {
                source: self.id.clone(),
                epoch,
                id: id.clone(),
                revision,
                provider: provider.clone(),
                representations,
                reply,
            })
    }

    pub(crate) fn publish_enrichment_batch_if_current(
        &self,
        updates: Vec<EnrichmentUpdate>,
        state_epoch: ProducerEpoch,
        provider: &crate::representation::ProviderIdentity,
        state: RepresentationState,
    ) -> Result<Vec<bool>, EngineError> {
        self.engine
            .request(|reply| Command::PublishEnrichmentBatch {
                source: self.id.clone(),
                updates,
                state_epoch,
                provider: provider.clone(),
                state,
                reply,
            })
    }

    pub fn remove(&self, key: impl Into<std::ffi::OsString>) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().remove(key))
    }

    pub fn apply_batch(&self, batch: Batch) -> Result<ApplyAck, EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine.request(|reply| Command::ApplyBatch {
            source,
            epoch,
            replacement_id: None,
            batch,
            reply,
        })
    }

    /// Applies a visible batch and returns the submitted epoch and committed
    /// revision ticket for each upsert. Removals do not produce tickets.
    #[allow(clippy::type_complexity)]
    pub fn apply_batch_with_item_revisions(
        &self,
        batch: Batch,
    ) -> Result<(ApplyAck, ProducerEpoch, Vec<(ItemId, ItemRevision)>), EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine
            .request(|reply| Command::ApplyBatchWithItemRevisions {
                source,
                epoch,
                batch,
                reply,
            })
    }

    /// Check a compact reading ticket before rebuilding or analyzing its
    /// original fields. The conditional representation upsert still performs
    /// the final revision/epoch check after provider work finishes.
    pub fn validate_registered_ticket(
        &self,
        id: &ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
    ) -> Result<bool, EngineError> {
        if id.source() != self.id() || self.producer().epoch() != epoch {
            return Ok(false);
        }
        self.engine.validate_item(id, revision)
    }

    /// Check a batch of reading tickets before provider analysis. A later
    /// conditional upsert still rejects any item changed after this check.
    pub fn validate_registered_tickets(
        &self,
        tickets: &[(&ItemId, ItemRevision, ProducerEpoch)],
    ) -> Result<Vec<bool>, EngineError> {
        let pairs = tickets
            .iter()
            .map(|(id, revision, _)| (*id, *revision))
            .collect::<Vec<_>>();
        let revisions_current = self.engine.validate_items(&pairs)?;
        let epoch = self.producer().epoch();
        Ok(tickets
            .iter()
            .zip(revisions_current)
            .map(|((id, _, ticket_epoch), current)| {
                current && id.source() == self.id() && *ticket_epoch == epoch
            })
            .collect())
    }

    pub fn set_state(&self, state: SourceState) -> Result<StoreRevision, EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine.request(|reply| Command::SetSourceState {
            source,
            epoch,
            state,
            reply,
        })
    }

    pub fn set_representation_state(
        &self,
        state: RepresentationState,
    ) -> Result<StoreRevision, EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine
            .request(|reply| Command::SetRepresentationState {
                source,
                epoch,
                state,
                reply,
            })
    }

    pub fn set_representation_provider(
        &self,
        provider: &crate::representation::ProviderIdentity,
        state: RepresentationState,
    ) -> Result<StoreRevision, EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        self.engine
            .request(|reply| Command::SetRepresentationProvider {
                source,
                epoch,
                provider: provider.clone(),
                state,
                reply,
            })
    }

    pub fn set_representation_state_if_provider(
        &self,
        epoch: ProducerEpoch,
        provider: &crate::representation::ProviderIdentity,
        state: RepresentationState,
    ) -> Result<bool, EngineError> {
        self.engine
            .request(|reply| Command::SetRepresentationStateIfProvider {
                source: self.id.clone(),
                epoch,
                provider: provider.clone(),
                state,
                reply,
            })
    }

    pub fn begin_replace(&self, mode: ReplaceMode) -> Result<ReplaceSession, EngineError> {
        let source = self.id.clone();
        let epoch = ProducerEpoch::new(self.epoch.load(Ordering::Acquire));
        let (replacement_id, replacement_epoch) =
            self.engine.request(|reply| Command::BeginReplace {
                source: source.clone(),
                epoch,
                mode,
                reply,
            })?;
        self.epoch
            .fetch_max(replacement_epoch.get(), Ordering::AcqRel);
        Ok(ReplaceSession {
            engine: self.engine.clone(),
            source,
            epoch: replacement_epoch,
            replacement_id,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Producer {
    engine: Engine,
    source: SourceId,
    epoch: ProducerEpoch,
}

impl Producer {
    #[must_use]
    pub const fn epoch(&self) -> ProducerEpoch {
        self.epoch
    }

    #[must_use]
    pub fn source_id(&self) -> &SourceId {
        &self.source
    }

    pub fn upsert(&self, item: Item) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().upsert(item))
    }

    pub fn remove(&self, key: impl Into<std::ffi::OsString>) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().remove(key))
    }

    pub fn apply_batch(&self, batch: Batch) -> Result<ApplyAck, EngineError> {
        let source = self.source.clone();
        let epoch = self.epoch;
        self.engine.request(|reply| Command::ApplyBatch {
            source,
            epoch,
            replacement_id: None,
            batch,
            reply,
        })
    }

    pub fn set_state(&self, state: SourceState) -> Result<StoreRevision, EngineError> {
        let source = self.source.clone();
        let epoch = self.epoch;
        self.engine.request(|reply| Command::SetSourceState {
            source,
            epoch,
            state,
            reply,
        })
    }
}

#[derive(Debug)]
pub struct ReplaceSession {
    engine: Engine,
    source: SourceId,
    epoch: ProducerEpoch,
    replacement_id: u64,
}

impl ReplaceSession {
    pub fn upsert(&self, item: Item) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().upsert(item))
    }

    pub fn remove(&self, key: impl Into<std::ffi::OsString>) -> Result<ApplyAck, EngineError> {
        self.apply_batch(Batch::new().remove(key))
    }

    pub fn apply_batch(&self, batch: Batch) -> Result<ApplyAck, EngineError> {
        let source = self.source.clone();
        let epoch = self.epoch;
        let replacement_id = self.replacement_id;
        self.engine.request(|reply| Command::ApplyBatch {
            source,
            epoch,
            replacement_id: Some(replacement_id),
            batch,
            reply,
        })
    }

    pub fn commit(self) -> Result<ApplyAck, EngineError> {
        let source = self.source;
        let epoch = self.epoch;
        let replacement_id = self.replacement_id;
        self.engine.request(|reply| Command::CommitReplace {
            source,
            epoch,
            replacement_id,
            reply,
        })
    }

    pub fn abort(self) -> Result<StoreRevision, EngineError> {
        let source = self.source;
        let epoch = self.epoch;
        let replacement_id = self.replacement_id;
        self.engine.request(|reply| Command::AbortReplace {
            source,
            epoch,
            replacement_id,
            reply,
        })
    }
}

#[derive(Debug)]
pub struct Subscription {
    engine: Engine,
    notifications: Receiver<()>,
}

impl Subscription {
    pub fn recv(&self) -> Result<Snapshot, EngineError> {
        self.notifications
            .recv()
            .map_err(|_| EngineError::Disconnected)?;
        self.engine.latest_snapshot()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<Snapshot>, EngineError> {
        match self.notifications.recv_timeout(timeout) {
            Ok(()) => self.engine.latest_snapshot().map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(EngineError::Disconnected),
        }
    }

    /// Waits for a coalesced Snapshot notification, or returns `None` when
    /// the caller's cancellation channel becomes ready. This only stops the
    /// wait; it does not cancel a query or change the Engine.
    pub fn recv_or_cancel(
        &self,
        cancellation: &Receiver<()>,
    ) -> Result<Option<Snapshot>, EngineError> {
        select_biased! {
            recv(cancellation) -> _ => Ok(None),
            recv(self.notifications) -> notification => {
                notification.map_err(|_| EngineError::Disconnected)?;
                self.engine.latest_snapshot().map(Some)
            },
        }
    }
}

pub(crate) struct EnrichmentUpdate {
    pub(crate) id: ItemId,
    pub(crate) revision: ItemRevision,
    pub(crate) epoch: ProducerEpoch,
    pub(crate) representations: Vec<RepresentationInput>,
}

enum Command {
    SetResultLimit {
        limit: NonZeroUsize,
        reply: Reply<()>,
    },
    MemoryDiagnostics {
        reply: Reply<MemoryDiagnostics>,
    },
    DiagnoseCandidate {
        id: ItemId,
        query_revision: QueryRevision,
        reply: Reply<CandidateDiagnostic>,
    },
    WatchCandidateTiming {
        id: Option<ItemId>,
        reply: Reply<()>,
    },
    DiagnoseCandidateCounterfactual {
        id: ItemId,
        query_revision: QueryRevision,
        hypothesis: CandidateCounterfactual,
        reply: Reply<CandidateCounterfactualDiagnostic>,
    },
    CreateSource {
        id: SourceId,
        reply: Reply<ProducerEpoch>,
    },
    AdvanceEpoch {
        source: SourceId,
        reply: Reply<ProducerEpoch>,
    },
    ApplyBatch {
        source: SourceId,
        epoch: ProducerEpoch,
        replacement_id: Option<u64>,
        batch: Batch,
        reply: Reply<ApplyAck>,
    },
    ApplyBatchWithItemRevisions {
        source: SourceId,
        epoch: ProducerEpoch,
        batch: Batch,
        reply: Reply<BatchRevisionReply>,
    },
    UpsertWithRevision {
        source: SourceId,
        epoch: ProducerEpoch,
        item: Item,
        reply: Reply<(ApplyAck, ItemRevision)>,
    },
    UpsertRepresentationsIfCurrent {
        source: SourceId,
        epoch: ProducerEpoch,
        id: ItemId,
        revision: ItemRevision,
        provider: crate::representation::ProviderIdentity,
        representations: Vec<crate::representation::RepresentationInput>,
        reply: Reply<bool>,
    },
    PublishEnrichmentBatch {
        source: SourceId,
        updates: Vec<EnrichmentUpdate>,
        state_epoch: ProducerEpoch,
        provider: crate::representation::ProviderIdentity,
        state: RepresentationState,
        reply: Reply<Vec<bool>>,
    },
    BeginReplace {
        source: SourceId,
        epoch: ProducerEpoch,
        mode: ReplaceMode,
        reply: Reply<(u64, ProducerEpoch)>,
    },
    CommitReplace {
        source: SourceId,
        epoch: ProducerEpoch,
        replacement_id: u64,
        reply: Reply<ApplyAck>,
    },
    AbortReplace {
        source: SourceId,
        epoch: ProducerEpoch,
        replacement_id: u64,
        reply: Reply<StoreRevision>,
    },
    SetSourceState {
        source: SourceId,
        epoch: ProducerEpoch,
        state: SourceState,
        reply: Reply<StoreRevision>,
    },
    SetRepresentationState {
        source: SourceId,
        epoch: ProducerEpoch,
        state: RepresentationState,
        reply: Reply<StoreRevision>,
    },
    SetRepresentationProvider {
        source: SourceId,
        epoch: ProducerEpoch,
        provider: crate::representation::ProviderIdentity,
        state: RepresentationState,
        reply: Reply<StoreRevision>,
    },
    SetRepresentationStateIfProvider {
        source: SourceId,
        epoch: ProducerEpoch,
        provider: crate::representation::ProviderIdentity,
        state: RepresentationState,
        reply: Reply<bool>,
    },
    SetQuery {
        query: String,
        options: QueryOptions,
        request: u64,
        reply: Reply<QueryRevision>,
    },
    ReplaceJapaneseExpander {
        expander: Arc<dyn JapaneseExpander>,
        request: u64,
        reply: Reply<Option<QueryRevision>>,
    },
    Subscribe {
        notifications: Sender<()>,
        reply: Reply<()>,
    },
    Validate {
        id: ItemId,
        revision: ItemRevision,
        reply: Reply<bool>,
    },
    ValidateBatch {
        items: Vec<(ItemId, ItemRevision)>,
        reply: Reply<Vec<bool>>,
    },
}

enum Control {
    Shutdown {
        reply: Option<Sender<Result<(), EngineError>>>,
    },
}

type Reply<T> = Sender<Result<T, EngineError>>;

type BatchRevisionReply = (ApplyAck, ProducerEpoch, Vec<(ItemId, ItemRevision)>);

#[derive(Debug)]
struct SearchToken {
    cancelled: AtomicBool,
}

impl Cancellation for SearchToken {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct PublicationCancellation<'a> {
    token: &'a SearchToken,
    requests: &'a AtomicU64,
    request: u64,
}

impl Cancellation for PublicationCancellation<'_> {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.token.is_cancelled() || self.requests.load(Ordering::Acquire) != self.request
    }
}

enum WorkerJob {
    Search {
        query_revision: QueryRevision,
        program: QueryProgram,
        items: Arc<[Arc<PreparedItem>]>,
        range: std::ops::Range<usize>,
        token: Arc<SearchToken>,
        profile: Arc<SearchProfile>,
        result_batch: NonZeroUsize,
        skip_ids: Option<Arc<std::collections::BTreeSet<ItemId>>>,
        priority: bool,
    },
    SearchChunks {
        query_revision: QueryRevision,
        program: QueryProgram,
        chunks: Arc<ItemChunks>,
        range: std::ops::Range<usize>,
        token: Arc<SearchToken>,
        profile: Arc<SearchProfile>,
        result_batch: NonZeroUsize,
        skip_ids: Option<Arc<std::collections::BTreeSet<ItemId>>>,
        priority: bool,
    },
}

struct Evaluation {
    item_index: usize,
    result: Result<Option<Score>, RankError>,
}

enum WorkerEvent {
    Progress {
        query_revision: QueryRevision,
        dictionary_generation: u64,
        items: Arc<[Arc<PreparedItem>]>,
        evaluations: Vec<Evaluation>,
        score_elapsed: Duration,
    },
    Done {
        query_revision: QueryRevision,
        dictionary_generation: u64,
        priority: bool,
    },
    Failed {
        query_revision: QueryRevision,
        dictionary_generation: u64,
        priority: bool,
        detail: String,
    },
}

enum CoordinatorEvent {
    Control(Result<Control, crossbeam_channel::RecvError>),
    Command(Result<Command, crossbeam_channel::RecvError>),
    Worker(Result<WorkerEvent, crossbeam_channel::RecvError>),
}

struct ActiveSearch {
    revision: QueryRevision,
    request: u64,
    program: QueryProgram,
    token: Arc<SearchToken>,
    pending_jobs: usize,
    pending_priority_jobs: usize,
    query_limitations: Vec<Limitation>,
    priority_snapshot_revision: StoreRevision,
    published_progress: bool,
    next_progress_items: usize,
    started_at: Instant,
    diagnostics: SearchDiagnostics,
    target_timing: Option<CandidateTiming>,
}

enum CacheOutcome {
    Unmatched,
    Matched(Score),
    Error(Limitation),
}

struct CachedEvaluation {
    item_revision: ItemRevision,
    rank_hint: i64,
    outcome: CacheOutcome,
}

struct CachedTrace {
    query_revision: QueryRevision,
    dictionary_generation: u64,
    item_revision: ItemRevision,
    score: Score,
    result: SearchResult,
}

#[derive(Clone, PartialEq, Eq)]
struct RankedCandidateKey {
    score: Score,
    rank_hint: i64,
    id: ItemId,
}

impl Ord for RankedCandidateKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.rank_hint.cmp(&self.rank_hint))
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for RankedCandidateKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_candidates(
    left: &PreparedItem,
    left_score: Score,
    right: &PreparedItem,
    right_score: Score,
) -> std::cmp::Ordering {
    left_score
        .cmp(&right_score)
        .then_with(|| right.rank_hint.cmp(&left.rank_hint))
        .then_with(|| left.id.cmp(&right.id))
}

fn is_append_only_query_extension(previous: &QueryProgram, next: &QueryProgram) -> bool {
    if previous.dictionary_generation() != next.dictionary_generation() {
        return false;
    }
    let previous_terms = previous.terms();
    let next_terms = next.terms();
    if previous_terms.is_empty() || next_terms.len() < previous_terms.len() {
        return false;
    }
    if next_terms.len() > previous_terms.len() {
        return previous_terms.iter().zip(next_terms).all(|(old, new)| {
            old.match_kind == new.match_kind && old.normalized == new.normalized
        });
    }

    let Some((previous_last, previous_prefix)) = previous_terms.split_last() else {
        return false;
    };
    let Some((next_last, next_prefix)) = next_terms.split_last() else {
        return false;
    };
    previous_prefix
        .iter()
        .zip(next_prefix)
        .all(|(old, new)| old.match_kind == new.match_kind && old.normalized == new.normalized)
        && previous_last.match_kind == next_last.match_kind
        && next_last.normalized.len() > previous_last.normalized.len()
        && next_last
            .normalized
            .starts_with(previous_last.normalized.as_ref())
}

fn counterfactual_probe<C: Cancellation>(
    scratch: &mut ScoreScratch,
    program: &QueryProgram,
    item: &PreparedItem,
    profile: &SearchProfile,
    cancellation: &C,
) -> CandidateProbeOutcome {
    match score_item_cancellable(scratch, program, item, profile, cancellation) {
        Ok(None) => CandidateProbeOutcome::Unmatched,
        Ok(Some(score)) => CandidateProbeOutcome::Matched(score),
        Err(error) => CandidateProbeOutcome::Error(Limitation::ResourceLimit {
            detail: error.to_string(),
        }),
    }
}

struct Coordinator {
    commands: Receiver<Command>,
    controls: Receiver<Control>,
    latest: Arc<RwLock<Arc<SnapshotData>>>,
    query_requests: Arc<AtomicU64>,
    compiler: QueryCompiler,
    config: EngineConfig,
    profile: Arc<SearchProfile>,
    store: Store,
    index: Option<CandidateIndex>,
    session_id: SessionId,
    query_revision: u64,
    current_query: Option<(String, bool)>,
    /// QueryOptions::all_occurrences of the current query.
    current_all_occurrences: bool,
    snapshot_sequence: u64,
    active: Option<ActiveSearch>,
    watched_candidate: Option<ItemId>,
    cache: BTreeMap<ItemId, CachedEvaluation>,
    ranked_cache: BTreeSet<RankedCandidateKey>,
    cache_errors: BTreeMap<ItemId, Limitation>,
    trace_cache: BTreeMap<ItemId, CachedTrace>,
    subscribers: Vec<Sender<()>>,
    jobs: Sender<WorkerJob>,
    job_backlog: VecDeque<WorkerJob>,
    job_capacity: usize,
    events: Receiver<WorkerEvent>,
    workers: Vec<JoinHandle<()>>,
    worker_memory: Vec<Arc<WorkerMemoryGauge>>,
    last_publish: Instant,
}

#[derive(Debug, Default)]
struct WorkerMemoryGauge {
    scratch_capacity_bytes: AtomicUsize,
}

impl Coordinator {
    fn new(
        commands: Receiver<Command>,
        controls: Receiver<Control>,
        latest: Arc<RwLock<Arc<SnapshotData>>>,
        query_requests: Arc<AtomicU64>,
        compiler: QueryCompiler,
        mut config: EngineConfig,
        indexed: bool,
    ) -> Self {
        let queue_capacity = config
            .command_capacity
            .get()
            .max(config.worker_count.get().saturating_mul(2));
        let (jobs_tx, jobs_rx) = bounded(queue_capacity);
        let (events_tx, events_rx) = bounded(queue_capacity);
        let worker_memory = (0..config.worker_count.get())
            .map(|_| Arc::new(WorkerMemoryGauge::default()))
            .collect::<Vec<_>>();
        let workers = worker_memory
            .iter()
            .enumerate()
            .map(|(index, gauge)| {
                let jobs = jobs_rx.clone();
                let events = events_tx.clone();
                let gauge = Arc::clone(gauge);
                thread::Builder::new()
                    .name(format!("kasane-worker-{index}"))
                    .spawn(move || worker_loop(&jobs, &events, &gauge))
                    .expect("worker thread creation should follow coordinator creation")
            })
            .collect();
        drop(events_tx);
        let profile = Arc::new(std::mem::take(&mut config.profile));
        Self {
            commands,
            controls,
            latest,
            query_requests,
            compiler,
            config,
            profile,
            store: Store::default(),
            index: indexed.then(CandidateIndex::new),
            session_id: SessionId::new(1),
            query_revision: 0,
            current_query: None,
            current_all_occurrences: false,
            snapshot_sequence: 0,
            active: None,
            watched_candidate: None,
            cache: BTreeMap::new(),
            ranked_cache: BTreeSet::new(),
            cache_errors: BTreeMap::new(),
            trace_cache: BTreeMap::new(),
            subscribers: Vec::new(),
            jobs: jobs_tx,
            job_backlog: VecDeque::with_capacity(queue_capacity),
            job_capacity: queue_capacity,
            events: events_rx,
            workers,
            worker_memory,
            last_publish: Instant::now(),
        }
    }

    fn run(mut self) {
        let shutdown_reply = loop {
            self.flush_jobs();
            let event = if self.job_backlog.len() >= self.job_capacity {
                select_biased! {
                    recv(self.controls) -> control => CoordinatorEvent::Control(control),
                    recv(self.events) -> event => CoordinatorEvent::Worker(event),
                }
            } else {
                select_biased! {
                    recv(self.controls) -> control => CoordinatorEvent::Control(control),
                    recv(self.commands) -> command => CoordinatorEvent::Command(command),
                    recv(self.events) -> event => CoordinatorEvent::Worker(event),
                }
            };
            match event {
                CoordinatorEvent::Control(Ok(Control::Shutdown { reply })) => break reply,
                CoordinatorEvent::Control(Err(_)) | CoordinatorEvent::Command(Err(_)) => {
                    break None;
                }
                CoordinatorEvent::Command(Ok(command)) => self.handle_command(command),
                CoordinatorEvent::Worker(Ok(event)) => self.handle_event(event),
                CoordinatorEvent::Worker(Err(_)) => break None,
            }
        };
        if let Some(active) = &self.active {
            active.token.cancelled.store(true, Ordering::Release);
        }
        self.job_backlog.clear();
        let (unused_jobs, _unused_jobs_rx) = bounded(1);
        let jobs = std::mem::replace(&mut self.jobs, unused_jobs);
        drop(jobs);
        let (_unused_events_tx, unused_events) = bounded(1);
        let events = std::mem::replace(&mut self.events, unused_events);
        drop(events);
        let mut worker_panicked = false;
        for worker in self.workers.drain(..) {
            worker_panicked |= worker.join().is_err();
        }
        if let Some(reply) = shutdown_reply {
            let result = if worker_panicked {
                Err(EngineError::Worker("search worker panicked".to_owned()))
            } else {
                Ok(())
            };
            let _ = reply.send(result);
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::SetResultLimit { limit, reply } => {
                if self.config.result_limit != limit {
                    self.config.result_limit = limit;
                    self.publish();
                }
                let _ = reply.send(Ok(()));
            }
            Command::MemoryDiagnostics { reply } => {
                let _ = reply.send(self.memory_diagnostics());
            }
            Command::DiagnoseCandidate {
                id,
                query_revision,
                reply,
            } => {
                let _ = reply.send(self.candidate_diagnostic(&id, query_revision));
            }
            Command::WatchCandidateTiming { id, reply } => {
                self.watched_candidate = id;
                if let Some(active) = &mut self.active {
                    // A late watch cannot claim queue or cache events that
                    // happened before this command was processed.
                    active.target_timing =
                        self.watched_candidate
                            .as_ref()
                            .map(|target| CandidateTiming {
                                item_revision: self.store.get(target).map(|item| item.revision),
                                ..CandidateTiming::default()
                            });
                }
                let _ = reply.send(Ok(()));
            }
            Command::DiagnoseCandidateCounterfactual {
                id,
                query_revision,
                hypothesis,
                reply,
            } => {
                let _ = reply.send(self.candidate_counterfactual(&id, query_revision, hypothesis));
            }
            Command::CreateSource { id, reply } => {
                let result = self.store.create_source(id).map_err(EngineError::from);
                if result.is_ok() {
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::AdvanceEpoch { source, reply } => {
                let result = self.store.advance_epoch(&source).map_err(EngineError::from);
                if result.is_ok() {
                    // Advancing a producer epoch disables its previous provider;
                    // discard readings from that provider before publishing.
                    let change = self.store.clear_source_representations(&source);
                    self.apply_change(change);
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::ApplyBatch {
                source,
                epoch,
                replacement_id,
                batch,
                reply,
            } => {
                let result = self
                    .store
                    .apply_batch_with_limits(
                        &source,
                        epoch,
                        replacement_id,
                        batch,
                        self.config.normalization,
                        self.config.store_limits,
                    )
                    .map(|change| {
                        let revision = change.revision;
                        self.apply_change(change);
                        ApplyAck {
                            store_revision: revision,
                        }
                    })
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::ApplyBatchWithItemRevisions {
                source,
                epoch,
                batch,
                reply,
            } => {
                let result = self
                    .store
                    .apply_batch_with_limits(
                        &source,
                        epoch,
                        None,
                        batch,
                        self.config.normalization,
                        self.config.store_limits,
                    )
                    .map(|change| {
                        let ack = ApplyAck {
                            store_revision: change.revision,
                        };
                        let tickets = change
                            .changed
                            .iter()
                            .map(|item| (item.id.clone(), item.revision))
                            .collect();
                        self.apply_change(change);
                        (ack, epoch, tickets)
                    })
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::UpsertWithRevision {
                source,
                epoch,
                item,
                reply,
            } => {
                let result = self
                    .store
                    .apply_batch_with_limits(
                        &source,
                        epoch,
                        None,
                        Batch::new().upsert(item),
                        self.config.normalization,
                        self.config.store_limits,
                    )
                    .map(|change| {
                        let item_revision = change.changed[0].revision;
                        let ack = ApplyAck {
                            store_revision: change.revision,
                        };
                        self.apply_change(change);
                        (ack, item_revision)
                    })
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::UpsertRepresentationsIfCurrent {
                source,
                epoch,
                id,
                revision,
                provider,
                representations,
                reply,
            } => {
                let current = self.store.get(&id);
                let eligible = id.source() == &source
                    && self.store.current_epoch(&source) == Ok(epoch)
                    && current.is_some_and(|item| item.revision == revision)
                    && self.store.representation_provider(&source) == Some(&provider)
                    && representations
                        .iter()
                        .all(|entry| entry.provider() == &provider);
                let result = if eligible {
                    let Some(item) = self.store.rehydrate(&id) else {
                        let _ = reply.send(Ok(false));
                        return;
                    };
                    let enriched = representations
                        .into_iter()
                        .fold(item, |item, representation| {
                            item.representation(representation)
                        });
                    self.store
                        .apply_if_revision(
                            &source,
                            epoch,
                            revision,
                            enriched,
                            self.config.normalization,
                            self.config.store_limits,
                        )
                        .map(|change| {
                            self.apply_change(change);
                            true
                        })
                        .map_err(EngineError::from)
                } else {
                    Ok(false)
                };
                let _ = reply.send(result);
            }
            Command::PublishEnrichmentBatch {
                source,
                updates,
                state_epoch,
                provider,
                state,
                reply,
            } => {
                let result =
                    self.publish_enrichment_batch(&source, updates, state_epoch, &provider, state);
                let _ = reply.send(result);
            }
            Command::BeginReplace {
                source,
                epoch,
                mode,
                reply,
            } => {
                let result = self
                    .store
                    .begin_replace(&source, epoch, mode)
                    .map(|(id, replacement_epoch, change)| {
                        self.apply_change(change);
                        self.publish();
                        (id, replacement_epoch)
                    })
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::CommitReplace {
                source,
                epoch,
                replacement_id,
                reply,
            } => {
                let result = self
                    .store
                    .commit_replace(&source, epoch, replacement_id)
                    .map(|change| {
                        let revision = change.revision;
                        self.apply_change(change);
                        ApplyAck {
                            store_revision: revision,
                        }
                    })
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::AbortReplace {
                source,
                epoch,
                replacement_id,
                reply,
            } => {
                let result = self
                    .store
                    .abort_replace(&source, epoch, replacement_id)
                    .map_err(EngineError::from);
                let _ = reply.send(result);
            }
            Command::SetSourceState {
                source,
                epoch,
                state,
                reply,
            } => {
                let result = self
                    .store
                    .set_source_state(&source, epoch, state)
                    .map_err(EngineError::from);
                if result.is_ok() {
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::SetRepresentationState {
                source,
                epoch,
                state,
                reply,
            } => {
                let result = self
                    .store
                    .set_representation_state(&source, epoch, state)
                    .map_err(EngineError::from);
                if result.is_ok() {
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::SetRepresentationProvider {
                source,
                epoch,
                provider,
                state,
                reply,
            } => {
                let previous = self.store.representation_provider(&source).cloned();
                let switched = previous.as_ref() != Some(&provider);
                let result = self
                    .store
                    .set_representation_provider(&source, epoch, provider, state)
                    .map(|revision| {
                        if switched {
                            let change = self.store.clear_source_representations(&source);
                            let current = change.revision;
                            self.apply_change(change);
                            current
                        } else {
                            revision
                        }
                    })
                    .map_err(EngineError::from);
                if result.is_ok() {
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::SetRepresentationStateIfProvider {
                source,
                epoch,
                provider,
                state,
                reply,
            } => {
                let result = self
                    .store
                    .set_representation_state_if_provider(&source, epoch, &provider, state)
                    .map_err(EngineError::from);
                if result == Ok(true) {
                    self.publish();
                }
                let _ = reply.send(result);
            }
            Command::SetQuery {
                query,
                options,
                request,
                reply,
            } => {
                let single_term = options.single_term;
                let compiled = self.compiler.compile_cancellable(&query, single_term, &|| {
                    self.query_requests.load(Ordering::Acquire) != request
                });
                let result = match compiled {
                    Ok(mut program) if self.query_requests.load(Ordering::Acquire) == request => {
                        program.set_all_occurrences(options.all_occurrences);
                        self.current_all_occurrences = options.all_occurrences;
                        self.current_query = Some((query, single_term));
                        Ok(self.start_query_requested(program, request))
                    }
                    Ok(_) => Err(EngineError::Compile(CompileError::Cancelled)),
                    Err(error) => Err(EngineError::from(error)),
                };
                let _ = reply.send(result);
            }
            Command::ReplaceJapaneseExpander {
                expander,
                request,
                reply,
            } => {
                let replacement = self.compiler.with_shared_expander(expander);
                let superseded = || self.query_requests.load(Ordering::Acquire) != request;
                let compiled = if superseded() {
                    Some(Err(CompileError::Cancelled))
                } else {
                    self.current_query.as_ref().map(|(query, single_term)| {
                        replacement
                            .compile_cancellable(query, *single_term, &superseded)
                            .map(|mut program| {
                                program.set_all_occurrences(self.current_all_occurrences);
                                program
                            })
                    })
                };
                let result = match compiled {
                    Some(Ok(program)) if !superseded() => {
                        self.compiler = replacement;
                        Ok(Some(self.start_query_requested(program, request)))
                    }
                    Some(Ok(_)) => Err(EngineError::Compile(CompileError::Cancelled)),
                    Some(Err(error)) => Err(EngineError::from(error)),
                    None => {
                        self.compiler = replacement;
                        Ok(None)
                    }
                };
                let _ = reply.send(result);
            }
            Command::Subscribe {
                notifications,
                reply,
            } => {
                let _ = notifications.try_send(());
                self.subscribers.push(notifications);
                let _ = reply.send(Ok(()));
            }
            Command::Validate {
                id,
                revision,
                reply,
            } => {
                let _ = reply.send(Ok(self.store.validate(&id, revision)));
            }
            Command::ValidateBatch { items, reply } => {
                let current = items
                    .iter()
                    .map(|(id, revision)| self.store.validate(id, *revision))
                    .collect();
                let _ = reply.send(Ok(current));
            }
        }
    }

    fn memory_diagnostics(&self) -> Result<MemoryDiagnostics, EngineError> {
        let mut memory = self.store.memory_diagnostics();
        if let Some(index) = &self.index {
            index.add_memory_diagnostics(&mut memory);
        }
        memory.cache_entry_payload_bytes =
            std::mem::size_of::<BTreeMap<ItemId, CachedEvaluation>>()
                + self.cache.len() * std::mem::size_of::<(ItemId, CachedEvaluation)>()
                + std::mem::size_of::<BTreeSet<RankedCandidateKey>>()
                + self.ranked_cache.len() * std::mem::size_of::<RankedCandidateKey>()
                + std::mem::size_of::<BTreeMap<ItemId, Limitation>>()
                + self.cache_errors.len() * std::mem::size_of::<(ItemId, Limitation)>()
                + std::mem::size_of::<BTreeMap<ItemId, CachedTrace>>()
                + self.trace_cache.len() * std::mem::size_of::<(ItemId, CachedTrace)>();
        memory.queued_job_header_capacity_bytes = std::mem::size_of::<VecDeque<WorkerJob>>()
            + self.job_backlog.capacity() * std::mem::size_of::<WorkerJob>();
        memory.worker_channel_slot_payload_bytes = self.job_capacity
            * (std::mem::size_of::<WorkerJob>() + std::mem::size_of::<WorkerEvent>());
        memory.worker_scratch_capacity_bytes = self
            .worker_memory
            .iter()
            .map(|gauge| gauge.scratch_capacity_bytes.load(Ordering::Acquire))
            .sum();
        memory.latest_snapshot_payload_bytes = self
            .latest
            .read()
            .map_err(|_| EngineError::Poisoned)?
            .retained_payload_bytes();
        memory.dictionary_payload_bytes = self.compiler.retained_expander_payload_bytes();
        Ok(memory)
    }

    fn candidate_diagnostic(
        &self,
        id: &ItemId,
        requested: QueryRevision,
    ) -> Result<CandidateDiagnostic, EngineError> {
        let current = self.active.as_ref().map(|active| active.revision);
        let Some(active) = self.active.as_ref() else {
            return Err(EngineError::StaleQueryRevision { requested, current });
        };
        if active.revision != requested
            || active.request != self.query_requests.load(Ordering::Acquire)
        {
            return Err(EngineError::StaleQueryRevision { requested, current });
        }
        let snapshot = {
            let latest = self.latest.read().map_err(|_| EngineError::Poisoned)?;
            Arc::clone(&*latest)
        };
        let store_revision = self.store.revision();
        let snapshot_current =
            snapshot.query_revision == requested && snapshot.store_revision == store_revision;
        let (source_state, representation_state) = self
            .store
            .source_status(id.source())
            .map_or((None, None), |(source, representation)| {
                (Some(source.clone()), Some(representation.clone()))
            });
        let item = self.store.get(id);
        let item_revision = item.map(|item| item.revision);
        let representation_kinds = item.map_or_else(Vec::new, |item| {
            item.representations
                .iter()
                .map(|representation| representation.kind)
                .collect()
        });
        let evaluation = match item {
            None => CandidateEvaluation::NotRegistered,
            Some(item) => match self
                .cache
                .get(id)
                .filter(|cached| cached.item_revision == item.revision)
            {
                None => CandidateEvaluation::Pending,
                Some(CachedEvaluation {
                    outcome: CacheOutcome::Unmatched,
                    ..
                }) => CandidateEvaluation::Unmatched,
                Some(CachedEvaluation {
                    outcome: CacheOutcome::Error(error),
                    ..
                }) => CandidateEvaluation::Error(error.clone()),
                Some(CachedEvaluation {
                    outcome: CacheOutcome::Matched(score),
                    ..
                }) => {
                    let mut evaluated = 0usize;
                    let mut errors = 0usize;
                    let mut better = 0usize;
                    for (other_id, cached) in &self.cache {
                        let Some(other) = self.store.get(other_id) else {
                            continue;
                        };
                        if other.revision != cached.item_revision {
                            continue;
                        }
                        evaluated += 1;
                        match &cached.outcome {
                            CacheOutcome::Matched(other_score) => {
                                if compare_candidates(other, *other_score, item, *score).is_lt() {
                                    better += 1;
                                }
                            }
                            CacheOutcome::Error(_) => errors += 1,
                            CacheOutcome::Unmatched => {}
                        }
                    }
                    let rank =
                        (evaluated == self.store.len() && errors == 0 && active.pending_jobs == 0)
                            .then_some(better);
                    CandidateEvaluation::Matched {
                        score: *score,
                        rank,
                    }
                }
            },
        };
        let term_evaluations = if let Some(item) = item
            && !matches!(
                &evaluation,
                CandidateEvaluation::NotRegistered | CandidateEvaluation::Pending
            ) {
            let cancellation = PublicationCancellation {
                token: active.token.as_ref(),
                requests: self.query_requests.as_ref(),
                request: active.request,
            };
            let probes = probe_item_terms(&active.program, item, &self.profile, &cancellation);
            if cancellation.is_cancelled() {
                return Err(EngineError::StaleQueryRevision { requested, current });
            }
            probes
                .into_iter()
                .map(|probe| CandidateTermDiagnostic {
                    match_kind: probe.match_kind,
                    outcome: match probe.outcome {
                        Ok(None) => CandidateTermOutcome::Unmatched,
                        Ok(Some(found)) => CandidateTermOutcome::Matched {
                            surface: match found.surface {
                                ProbeSurface::Original => CandidateSurface::Original,
                                ProbeSurface::Representation(kind) => {
                                    CandidateSurface::Representation(kind)
                                }
                            },
                            interpretation: found.interpretation,
                            typing_correction: found.typing_correction,
                            cost: found.cost,
                        },
                        Err(error) => CandidateTermOutcome::Error(Limitation::ResourceLimit {
                            detail: error.to_string(),
                        }),
                    },
                })
                .collect()
        } else {
            Vec::new()
        };
        let displayed_rank = snapshot_current
            .then(|| {
                snapshot.results.iter().position(|result| {
                    result.item.id == *id && Some(result.item.revision) == item_revision
                })
            })
            .flatten();
        let mut limitations = active.query_limitations.clone();
        if snapshot_current {
            for limitation in &snapshot.limitations {
                if !limitations.contains(limitation) {
                    limitations.push(limitation.clone());
                }
            }
        }
        if active.request != self.query_requests.load(Ordering::Acquire) {
            return Err(EngineError::StaleQueryRevision { requested, current });
        }
        let (priority_at_query_start, priority_snapshot_revision) =
            self.index.as_ref().map_or((None, None), |index| {
                let selected = (store_revision == active.priority_snapshot_revision).then(|| {
                    self.store.get(id).is_some()
                        && index
                            .priority_ids(&active.program)
                            .iter()
                            .any(|selected| selected == id)
                });
                (selected, Some(active.priority_snapshot_revision))
            });
        let timing = (self.watched_candidate.as_ref() == Some(id))
            .then_some(active.target_timing)
            .flatten()
            .filter(|timing| timing.item_revision == item_revision);
        Ok(CandidateDiagnostic {
            query_revision: requested,
            store_revision,
            item_revision,
            source_state,
            representation_state,
            representation_kinds,
            query_interpretations: active.program.diagnostic_interpretations(),
            term_evaluations,
            priority_at_query_start,
            priority_snapshot_revision,
            timing,
            evaluation,
            snapshot_current,
            snapshot_coverage: snapshot.coverage,
            displayed_rank,
            limitations,
        })
    }

    fn candidate_counterfactual(
        &self,
        id: &ItemId,
        requested: QueryRevision,
        hypothesis: CandidateCounterfactual,
    ) -> Result<CandidateCounterfactualDiagnostic, EngineError> {
        let current = self.active.as_ref().map(|active| active.revision);
        let Some(active) = self.active.as_ref() else {
            return Err(EngineError::StaleQueryRevision { requested, current });
        };
        if active.revision != requested
            || active.request != self.query_requests.load(Ordering::Acquire)
        {
            return Err(EngineError::StaleQueryRevision { requested, current });
        }
        if hypothesis.proposed_query.is_none() && hypothesis.proposed_representation.is_none() {
            return Err(EngineError::CounterfactualHypothesisMissing);
        }
        let item = self
            .store
            .get(id)
            .ok_or(EngineError::CounterfactualCandidateMissing)?;
        if self
            .cache
            .get(id)
            .is_none_or(|cached| cached.item_revision != item.revision)
        {
            return Err(EngineError::CounterfactualEvaluationPending);
        }
        let cancellation = PublicationCancellation {
            token: active.token.as_ref(),
            requests: self.query_requests.as_ref(),
            request: active.request,
        };
        let proposed_item = if let Some(representation) = hypothesis.proposed_representation {
            if item.representations.len() >= MAX_REPRESENTATIONS_PER_ITEM {
                return Err(EngineError::CounterfactualRepresentationLimit);
            }
            let origin = representation
                .origins()
                .first()
                .ok_or(RepresentationError::MissingOrigins)?;
            let original = item
                .fields
                .iter()
                .find(|field| field.id == *origin.field_id())
                .and_then(|field| field.values.get(origin.value_index()))
                .ok_or(EngineError::CounterfactualOriginMissing)?;
            representation.validate(
                CandidateText::for_item(
                    id,
                    origin.field_id(),
                    origin.value_index(),
                    original.original(),
                ),
                RepresentationLimits {
                    max_text_bytes: self.config.store_limits.max_value_bytes,
                    ..RepresentationLimits::default()
                },
            )?;
            let (kind, text, origins, provider, confidence, cost) = representation.into_parts();
            let text = prepare(text, self.config.normalization);
            let joint = if matches!(
                kind,
                crate::representation::RepresentationKind::ReadingKana
                    | crate::representation::RepresentationKind::ReadingMixed
                    | crate::representation::RepresentationKind::ReadingRomaji
                    | crate::representation::RepresentationKind::ReadingMixedRomaji
            ) {
                crate::joint::JointCandidate::from_reading(original, &text, &origins)
            } else {
                None
            };
            let mut proposed = item.as_ref().clone();
            proposed
                .representations
                .push(Arc::new(PreparedRepresentation {
                    kind,
                    text,
                    origins,
                    provider,
                    confidence,
                    cost,
                    joint,
                }));
            Some(proposed)
        } else {
            None
        };
        let proposed_program = if let Some(query) = hypothesis.proposed_query {
            if query.trim().is_empty() {
                return Err(EngineError::CounterfactualQueryEmpty);
            }
            let single_term = self
                .current_query
                .as_ref()
                .is_some_and(|(_, single)| *single);
            let program = match self
                .compiler
                .compile_cancellable(&query, single_term, &|| cancellation.is_cancelled())
            {
                Ok(program) => program,
                Err(CompileError::Cancelled) => {
                    return Err(EngineError::StaleQueryRevision { requested, current });
                }
                Err(other) => return Err(other.into()),
            };
            if program.terms().is_empty() {
                return Err(EngineError::CounterfactualQueryEmpty);
            }
            Some(program)
        } else {
            None
        };
        let mut scratch = ScoreScratch::default();
        let baseline = counterfactual_probe(
            &mut scratch,
            &active.program,
            item,
            &self.profile,
            &cancellation,
        );
        let candidate_only = proposed_item.as_ref().map(|proposed| {
            counterfactual_probe(
                &mut scratch,
                &active.program,
                proposed,
                &self.profile,
                &cancellation,
            )
        });
        let query_only = proposed_program.as_ref().map(|program| {
            counterfactual_probe(&mut scratch, program, item, &self.profile, &cancellation)
        });
        let joint = proposed_program.as_ref().and_then(|program| {
            proposed_item.as_ref().map(|proposed| {
                counterfactual_probe(
                    &mut scratch,
                    program,
                    proposed,
                    &self.profile,
                    &cancellation,
                )
            })
        });
        if cancellation.is_cancelled() {
            return Err(EngineError::StaleQueryRevision { requested, current });
        }
        Ok(CandidateCounterfactualDiagnostic {
            query_revision: requested,
            store_revision: self.store.revision(),
            item_revision: item.revision,
            dictionary_generation: active.program.dictionary_generation(),
            baseline,
            candidate_only,
            query_only,
            joint,
        })
    }

    #[cfg(test)]
    fn start_query(&mut self, program: QueryProgram) -> QueryRevision {
        let request = self.query_requests.load(Ordering::Acquire);
        self.start_query_requested(program, request)
    }

    fn start_query_requested(&mut self, program: QueryProgram, request: u64) -> QueryRevision {
        let started_at = Instant::now();
        let query_extension_priority = self
            .active
            .as_ref()
            .filter(|active| {
                self.config.query_extension_priority_limit > 0
                    && is_append_only_query_extension(&active.program, &program)
            })
            .map(|_| {
                self.ranked_cache
                    .iter()
                    .take(self.config.query_extension_priority_limit)
                    .map(|entry| entry.id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Some(active) = &self.active {
            active.token.cancelled.store(true, Ordering::Release);
        }
        self.job_backlog.clear();
        self.query_revision = self.query_revision.wrapping_add(1);
        let revision = QueryRevision::new(self.query_revision);
        let token = Arc::new(SearchToken {
            cancelled: AtomicBool::new(false),
        });
        let query_limitations = program.limitations().to_vec();
        let target_timing = self
            .watched_candidate
            .as_ref()
            .map(|target| CandidateTiming {
                item_revision: self.store.get(target).map(|item| item.revision),
                ..CandidateTiming::default()
            });
        self.active = Some(ActiveSearch {
            revision,
            request,
            program,
            token,
            pending_jobs: 0,
            pending_priority_jobs: 0,
            query_limitations,
            priority_snapshot_revision: self.store.revision(),
            published_progress: false,
            next_progress_items: self.config.snapshot_batch.get(),
            started_at,
            diagnostics: SearchDiagnostics::default(),
            target_timing,
        });
        self.cache.clear();
        self.ranked_cache.clear();
        self.cache_errors.clear();
        self.trace_cache.clear();
        let snapshot_started = Instant::now();
        let items = self.store.items_snapshot();
        if let Some(active) = &mut self.active {
            active.diagnostics.item_snapshot = snapshot_started.elapsed();
        }
        self.schedule_indexed_query(items, query_extension_priority);
        if let Some(active) = &mut self.active
            && let Some(timing) = &mut active.target_timing
            && timing.item_revision.is_some()
        {
            timing.initial_scheduled = Some(active.started_at.elapsed());
        }
        self.publish();
        revision
    }

    fn publish_enrichment_batch(
        &mut self,
        source: &SourceId,
        updates: Vec<EnrichmentUpdate>,
        state_epoch: ProducerEpoch,
        provider: &crate::representation::ProviderIdentity,
        state: RepresentationState,
    ) -> Result<Vec<bool>, EngineError> {
        let mut accepted = vec![false; updates.len()];
        let mut items = Vec::with_capacity(updates.len());
        let mut seen = BTreeSet::new();
        let active_epoch = self.store.current_epoch(source).ok();
        let active_provider = self.store.representation_provider(source);
        for (index, update) in updates.into_iter().enumerate() {
            if update.id.source() != source
                || active_epoch != Some(update.epoch)
                || active_provider != Some(provider)
                || update.representations.is_empty()
                || !update
                    .representations
                    .iter()
                    .all(|entry| entry.provider() == provider)
                || match self.store.get(&update.id) {
                    Some(item) => item.revision != update.revision,
                    None => true,
                }
                || !seen.insert(update.id.clone())
            {
                continue;
            }
            let Some(original) = self.store.rehydrate(&update.id) else {
                continue;
            };
            items.push(
                update
                    .representations
                    .into_iter()
                    .fold(original, |item, representation| {
                        item.representation(representation)
                    }),
            );
            accepted[index] = true;
        }

        if items.is_empty() {
            if self.store.set_representation_state_if_provider(
                source,
                state_epoch,
                provider,
                state,
            )? {
                self.publish();
            }
            return Ok(accepted);
        }

        let limit = self.config.store_limits.max_batch_mutations;
        if items.len() <= limit {
            let batch = items.into_iter().fold(Batch::new(), Batch::upsert);
            let change = self.store.apply_batch_with_limits(
                source,
                active_epoch.expect("eligible update has current epoch"),
                None,
                batch,
                self.config.normalization,
                self.config.store_limits,
            )?;
            let has_change = !change.changed.is_empty() || !change.removed.is_empty();
            let state_result = self.store.set_representation_state_if_provider(
                source,
                state_epoch,
                provider,
                state,
            );
            self.apply_change(change);
            if !has_change && state_result == Ok(true) {
                self.publish();
            }
            state_result?;
        } else {
            // Custom StoreLimits may allow fewer mutations than the queue's
            // publish batch. Preserve the same per-item acceptance in that
            // case while still using one writer request for the whole group.
            let mut batch = Batch::new();
            let mut batch_len = 0;
            for item in items {
                batch = batch.upsert(item);
                batch_len += 1;
                if batch_len == limit.max(1) {
                    let change = self.store.apply_batch_with_limits(
                        source,
                        active_epoch.expect("eligible update has current epoch"),
                        None,
                        batch,
                        self.config.normalization,
                        self.config.store_limits,
                    )?;
                    self.apply_change(change);
                    batch = Batch::new();
                    batch_len = 0;
                }
            }
            if batch_len > 0 {
                let change = self.store.apply_batch_with_limits(
                    source,
                    active_epoch.expect("eligible update has current epoch"),
                    None,
                    batch,
                    self.config.normalization,
                    self.config.store_limits,
                )?;
                self.apply_change(change);
            }
            if self.store.set_representation_state_if_provider(
                source,
                state_epoch,
                provider,
                state,
            )? {
                self.publish();
            }
        }
        Ok(accepted)
    }

    fn remove_cached_evaluation(&mut self, id: &ItemId) {
        let Some(previous) = self.cache.remove(id) else {
            return;
        };
        match previous.outcome {
            CacheOutcome::Matched(score) => {
                self.ranked_cache.remove(&RankedCandidateKey {
                    score,
                    rank_hint: previous.rank_hint,
                    id: id.clone(),
                });
            }
            CacheOutcome::Error(_) => {
                self.cache_errors.remove(id);
            }
            CacheOutcome::Unmatched => {}
        }
    }

    fn insert_cached_evaluation(&mut self, item: &PreparedItem, outcome: CacheOutcome) {
        let trace_is_current = self.trace_cache.get(&item.id).is_some_and(|trace| {
            trace.item_revision == item.revision
                && matches!(&outcome, CacheOutcome::Matched(score) if *score == trace.score)
        });
        if !trace_is_current {
            self.trace_cache.remove(&item.id);
        }
        self.remove_cached_evaluation(&item.id);
        match &outcome {
            CacheOutcome::Matched(score) => {
                self.ranked_cache.insert(RankedCandidateKey {
                    score: *score,
                    rank_hint: item.rank_hint,
                    id: item.id.clone(),
                });
            }
            CacheOutcome::Error(limitation) => {
                self.cache_errors
                    .insert(item.id.clone(), limitation.clone());
            }
            CacheOutcome::Unmatched => {}
        }
        self.cache.insert(
            item.id.clone(),
            CachedEvaluation {
                item_revision: item.revision,
                rank_hint: item.rank_hint,
                outcome,
            },
        );
    }

    fn apply_change(&mut self, change: StoreChange) {
        if change.changed.is_empty() && change.removed.is_empty() {
            return;
        }
        let changed_target = self.watched_candidate.as_ref().and_then(|target| {
            change
                .changed
                .iter()
                .find(|item| item.id == *target)
                .map(|item| item.revision)
        });
        let removed_target = self
            .watched_candidate
            .as_ref()
            .is_some_and(|target| change.removed.iter().any(|removed| removed == target));
        if let Some(index) = &mut self.index {
            index.apply_change(&change);
        }
        for id in change.removed {
            self.remove_cached_evaluation(&id);
            self.trace_cache.remove(&id);
        }
        for item in &change.changed {
            self.remove_cached_evaluation(&item.id);
            self.trace_cache.remove(&item.id);
        }
        if !change.changed.is_empty() {
            let len = change.changed.len();
            self.schedule(Arc::from(change.changed), 0..len);
        }
        if let Some(active) = &mut self.active
            && let Some(timing) = &mut active.target_timing
        {
            if let Some(revision) = changed_target {
                *timing = CandidateTiming {
                    item_revision: Some(revision),
                    update_scheduled: Some(active.started_at.elapsed()),
                    ..CandidateTiming::default()
                };
            } else if removed_target {
                *timing = CandidateTiming::default();
            }
        }
        self.publish();
    }

    fn schedule_indexed_query(
        &mut self,
        items: Arc<ItemChunks>,
        query_extension_priority: Vec<ItemId>,
    ) {
        let Some(active) = &self.active else {
            return;
        };
        let priority_started = Instant::now();
        let priority_selection = self
            .index
            .as_ref()
            .map(|index| index.priority_selection(&active.program));
        let index_priority_empty = match &priority_selection {
            Some(selection) => selection.ids.is_empty(),
            None => true,
        };
        if index_priority_empty && query_extension_priority.is_empty() {
            if let Some(active) = &mut self.active {
                active.diagnostics.priority_selection = priority_started.elapsed();
            }
            self.schedule_chunks(items, None);
            return;
        }

        // Exact, reading, prefix, boundary, and consonant hints form a small
        // publication barrier. Broader character and n-gram hints stay ahead
        // of the complete scan but do not delay that selective Snapshot.
        // Even if a posting were stale, only live prepared items enter a job.
        let mut selected = std::collections::BTreeSet::new();
        let mut extension_items = Vec::with_capacity(query_extension_priority.len());
        for id in query_extension_priority {
            if let Some(item) = self.store.get(&id)
                && selected.insert(id)
            {
                extension_items.push(Arc::clone(item));
            }
        }
        let extension_len = extension_items.len();
        let mut publish_priority = Vec::new();
        let mut remaining_priority = Vec::new();
        if let Some(priority_selection) = priority_selection {
            publish_priority.reserve(priority_selection.publish_len);
            remaining_priority.reserve(
                priority_selection
                    .ids
                    .len()
                    .saturating_sub(priority_selection.publish_len),
            );
            for (position, id) in priority_selection.ids.into_iter().enumerate() {
                if let Some(item) = self.store.get(&id)
                    && selected.insert(id)
                {
                    if position < priority_selection.publish_len {
                        publish_priority.push(Arc::clone(item));
                    } else {
                        remaining_priority.push(Arc::clone(item));
                    }
                }
            }
        }
        if publish_priority.is_empty() && !extension_items.is_empty() {
            publish_priority.push(extension_items.remove(0));
        }
        extension_items.append(&mut remaining_priority);
        remaining_priority = extension_items;
        let publish_priority: Arc<[Arc<PreparedItem>]> = Arc::from(publish_priority);
        let remaining_priority: Arc<[Arc<PreparedItem>]> = Arc::from(remaining_priority);
        let publish_priority_len = publish_priority.len();
        let remaining_priority_len = remaining_priority.len();
        let priority_len = publish_priority_len + remaining_priority_len;
        let full_len = items.len;
        if let Some(active) = &mut self.active {
            active.diagnostics.priority_selection = priority_started.elapsed();
            active.diagnostics.priority_items = priority_len;
            active.diagnostics.query_extension_priority_items = extension_len;
        }
        self.schedule_priority(publish_priority, 0..publish_priority_len);
        self.schedule(remaining_priority, 0..remaining_priority_len);
        let watched_priority_revision = self.watched_candidate.as_ref().and_then(|target| {
            selected
                .contains(target)
                .then(|| self.store.get(target).map(|item| item.revision))
                .flatten()
        });
        if let Some(active) = &mut self.active
            && let Some(timing) = &mut active.target_timing
            && timing.item_revision == watched_priority_revision
            && watched_priority_revision.is_some()
        {
            timing.priority_scheduled = Some(active.started_at.elapsed());
        }
        if selected.len() == full_len {
            return;
        }
        // Reuse the complete immutable chunk set and skip the small priority
        // set in workers. No O(N) pointer array is made on this keystroke.
        self.schedule_chunks(items, Some(Arc::new(selected)));
    }

    fn schedule_chunks(
        &mut self,
        chunks: Arc<ItemChunks>,
        skip_ids: Option<Arc<std::collections::BTreeSet<ItemId>>>,
    ) {
        let total = chunks.chunks.len();
        if total == 0 {
            return;
        }
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let jobs = self.config.worker_count.get().min(total);
        let group = total.div_ceil(jobs);
        for start in (0..total).step_by(group) {
            let job = WorkerJob::SearchChunks {
                query_revision: active.revision,
                program: active.program.clone(),
                chunks: Arc::clone(&chunks),
                range: start..(start + group).min(total),
                token: Arc::clone(&active.token),
                profile: Arc::clone(&self.profile),
                result_batch: self.config.snapshot_batch,
                skip_ids: skip_ids.clone(),
                priority: false,
            };
            self.job_backlog.push_back(job);
            active.pending_jobs += 1;
        }
    }

    fn schedule(&mut self, items: Arc<[Arc<PreparedItem>]>, full_range: std::ops::Range<usize>) {
        self.schedule_skipping(items, full_range, None, false);
    }

    fn schedule_priority(
        &mut self,
        items: Arc<[Arc<PreparedItem>]>,
        full_range: std::ops::Range<usize>,
    ) {
        self.schedule_skipping(items, full_range, None, true);
    }

    fn schedule_skipping(
        &mut self,
        items: Arc<[Arc<PreparedItem>]>,
        full_range: std::ops::Range<usize>,
        skip_ids: Option<Arc<std::collections::BTreeSet<ItemId>>>,
        priority: bool,
    ) {
        if full_range.is_empty() {
            return;
        }
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let total = full_range.len();
        let jobs = self.config.worker_count.get().min(total);
        let chunk = total.div_ceil(jobs);
        for start in (full_range.start..full_range.end).step_by(chunk) {
            let end = (start + chunk).min(full_range.end);
            let job = WorkerJob::Search {
                query_revision: active.revision,
                program: active.program.clone(),
                items: Arc::clone(&items),
                range: start..end,
                token: Arc::clone(&active.token),
                profile: Arc::clone(&self.profile),
                result_batch: self.config.snapshot_batch,
                skip_ids: skip_ids.clone(),
                priority,
            };
            self.job_backlog.push_back(job);
            active.pending_jobs += 1;
            active.pending_priority_jobs += usize::from(priority);
        }
    }

    fn flush_jobs(&mut self) {
        while let Some(job) = self.job_backlog.pop_front() {
            match self.jobs.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(job)) => {
                    self.job_backlog.push_front(job);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.job_backlog.clear();
                    break;
                }
            }
        }
    }

    fn handle_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Progress {
                query_revision,
                dictionary_generation,
                items,
                evaluations,
                score_elapsed,
            } => {
                let is_current = self.active.as_ref().is_some_and(|active| {
                    active.revision == query_revision
                        && active.program.dictionary_generation() == dictionary_generation
                });
                if !is_current {
                    return;
                }
                if let Some(active) = &mut self.active {
                    active.diagnostics.worker_score += score_elapsed;
                }
                for evaluation in evaluations {
                    let item = &items[evaluation.item_index];
                    let Some(current) = self.store.get(&item.id).cloned() else {
                        continue;
                    };
                    if current.revision != item.revision {
                        continue;
                    }
                    let outcome = match evaluation.result {
                        Ok(Some(score)) => CacheOutcome::Matched(score),
                        Ok(None) => CacheOutcome::Unmatched,
                        Err(error) => CacheOutcome::Error(Limitation::ResourceLimit {
                            detail: error.to_string(),
                        }),
                    };
                    self.insert_cached_evaluation(&current, outcome);
                    if self.watched_candidate.as_ref() == Some(&item.id)
                        && let Some(active) = &mut self.active
                        && let Some(timing) = &mut active.target_timing
                        && timing.item_revision == Some(item.revision)
                        && timing.evaluation_received.is_none()
                    {
                        timing.evaluation_received = Some(active.started_at.elapsed());
                    }
                }
                let evaluated = self.cache.len();
                let batch_size = self.config.snapshot_batch.get();
                let should_publish = self.active.as_mut().is_some_and(|active| {
                    if !active.published_progress
                        || (evaluated >= active.next_progress_items
                            && self.last_publish.elapsed() >= Duration::from_millis(16))
                    {
                        active.published_progress = true;
                        active.next_progress_items = evaluated
                            .saturating_mul(2)
                            .max(evaluated.saturating_add(batch_size));
                        true
                    } else {
                        false
                    }
                });
                if should_publish {
                    self.publish();
                }
            }
            WorkerEvent::Done {
                query_revision,
                dictionary_generation,
                priority,
            } => {
                let Some(active) = &mut self.active else {
                    return;
                };
                if active.revision != query_revision
                    || active.program.dictionary_generation() != dictionary_generation
                {
                    return;
                }
                active.pending_jobs = active.pending_jobs.saturating_sub(1);
                let priority_complete = if priority {
                    active.pending_priority_jobs = active.pending_priority_jobs.saturating_sub(1);
                    active.pending_priority_jobs == 0
                } else {
                    false
                };
                if priority_complete || active.pending_jobs == 0 {
                    self.publish();
                }
            }
            WorkerEvent::Failed {
                query_revision,
                dictionary_generation,
                priority,
                detail,
            } => {
                let Some(active) = &mut self.active else {
                    return;
                };
                if active.revision != query_revision
                    || active.program.dictionary_generation() != dictionary_generation
                {
                    return;
                }
                active.pending_jobs = active.pending_jobs.saturating_sub(1);
                if priority {
                    active.pending_priority_jobs = active.pending_priority_jobs.saturating_sub(1);
                }
                let limitation = Limitation::ResourceLimit { detail };
                if !active.query_limitations.contains(&limitation) {
                    active.query_limitations.push(limitation);
                }
                self.publish();
            }
        }
    }

    fn publish(&mut self) {
        let publish_started = Instant::now();
        let cancellation = self.active.as_ref().map(|active| PublicationCancellation {
            token: &active.token,
            requests: &self.query_requests,
            request: active.request,
        });
        if cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return;
        }
        let mut limitations = self
            .active
            .as_ref()
            .map_or_else(Vec::new, |active| active.query_limitations.clone());
        let cache_scan_started = Instant::now();
        for limitation in self.cache_errors.values() {
            if cancellation
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
            {
                return;
            }
            if !limitations.contains(limitation) {
                limitations.push(limitation.clone());
            }
        }
        let evaluated_items = self.cache.len();
        let matched_items = self.ranked_cache.len();
        let cache_scan = cache_scan_started.elapsed();
        let top_k_started = Instant::now();
        let result_limit = self.config.result_limit.get();
        let ranked = self
            .ranked_cache
            .iter()
            .filter_map(|entry| {
                let item = self.store.get(&entry.id)?;
                let cached = self.cache.get(&entry.id)?;
                (item.revision == cached.item_revision).then_some((item, entry.score))
            })
            .take(result_limit)
            .collect::<Vec<_>>();
        let top_k_selection = top_k_started.elapsed();

        if cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return;
        }

        let trace_started = Instant::now();
        let mut results = Vec::new();
        let mut trace_cache_hits = 0;
        let mut trace_cache_misses = 0;
        if let Some(active) = &self.active {
            let dictionary_generation = active.program.dictionary_generation();
            for (item, score) in ranked {
                let guard = cancellation
                    .as_ref()
                    .expect("active search has cancellation");
                if guard.is_cancelled() {
                    return;
                }
                if let Some(cached) = self.trace_cache.get(&item.id)
                    && cached.query_revision == active.revision
                    && cached.dictionary_generation == dictionary_generation
                    && cached.item_revision == item.revision
                    && cached.score == score
                {
                    results.push(cached.result.clone());
                    trace_cache_hits += 1;
                    continue;
                }
                trace_cache_misses += 1;
                match trace_result_cancellable(&active.program, item, score, &self.profile, guard) {
                    Ok(traced) => {
                        let result = SearchResult {
                            item: Arc::clone(item),
                            score,
                            highlights: Arc::from(traced.highlights),
                            evidence: Arc::from(traced.evidence),
                        };
                        self.trace_cache.insert(
                            item.id.clone(),
                            CachedTrace {
                                query_revision: active.revision,
                                dictionary_generation,
                                item_revision: item.revision,
                                score,
                                result: result.clone(),
                            },
                        );
                        results.push(result);
                    }
                    Err(error) => {
                        if guard.is_cancelled() {
                            return;
                        }
                        let limitation = Limitation::ResourceLimit {
                            detail: error.to_string(),
                        };
                        if !limitations.contains(&limitation) {
                            limitations.push(limitation);
                        }
                    }
                }
            }
        }
        // Only the displayed set is useful on the next progress publication.
        let displayed = results
            .iter()
            .map(|result| &result.item.id)
            .collect::<BTreeSet<_>>();
        self.trace_cache.retain(|id, _| displayed.contains(id));
        let top_k_trace = trace_started.elapsed();
        let watched_result_revision = self.watched_candidate.as_ref().and_then(|target| {
            results
                .iter()
                .find(|result| result.item.id == *target)
                .map(|result| result.item.revision)
        });

        let known_items = self.store.len();
        let remaining = known_items.saturating_sub(evaluated_items);
        let coverage = if remaining == 0 {
            Coverage::Complete
        } else {
            Coverage::Partial { remaining }
        };
        let query_revision = self
            .active
            .as_ref()
            .map_or(QueryRevision::new(0), |active| active.revision);
        let mut diagnostics = self
            .active
            .as_ref()
            .map_or_else(SearchDiagnostics::default, |active| active.diagnostics);
        diagnostics.cache_scan = cache_scan;
        diagnostics.top_k_selection = top_k_selection;
        diagnostics.top_k_trace = top_k_trace;
        diagnostics.cache_entries = self.cache.len();
        diagnostics.traced_results = results.len();
        diagnostics.trace_cache_hits = trace_cache_hits;
        diagnostics.trace_cache_misses = trace_cache_misses;
        diagnostics.publish_count += 1;
        diagnostics.query_elapsed = self
            .active
            .as_ref()
            .map_or(Duration::ZERO, |active| active.started_at.elapsed());
        diagnostics.publish_build = publish_started.elapsed();
        let snapshot = Arc::new(SnapshotData {
            session_id: self.session_id,
            query_revision,
            store_revision: self.store.revision(),
            sequence: SnapshotSequence::new(self.snapshot_sequence.wrapping_add(1)),
            results,
            known_items,
            evaluated_items,
            matched_items,
            coverage,
            source_states: self.store.source_states(),
            representation_states: self.store.representation_states(),
            limitations,
            versions: crate::model::VersionStamp::new(
                self.store.revision(),
                self.active
                    .as_ref()
                    .map_or(0, |active| active.program.dictionary_generation()),
            )
            .with_candidate_index(self.index.as_ref().map_or(0, CandidateIndex::generation)),
            diagnostics,
        });
        let mut latest = match self.latest.write() {
            Ok(latest) => latest,
            Err(poisoned) => poisoned.into_inner(),
        };
        // The request counter changes only while holding this write lock. A
        // newer submission cannot slip between this check and the Arc swap.
        if cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return;
        }
        self.last_publish = Instant::now();
        self.snapshot_sequence = self.snapshot_sequence.wrapping_add(1);
        *latest = snapshot;
        drop(latest);
        if let Some(active) = &mut self.active {
            active.diagnostics = diagnostics;
            if let Some(timing) = &mut active.target_timing
                && timing.item_revision == watched_result_revision
                && watched_result_revision.is_some()
                && timing.first_snapshot.is_none()
            {
                timing.first_snapshot = Some(active.started_at.elapsed());
            }
        }
        self.subscribers
            .retain(|subscriber| match subscriber.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => true,
                Err(TrySendError::Disconnected(())) => false,
            });
    }
}

struct WorkerSearch<'a> {
    query_revision: QueryRevision,
    program: &'a QueryProgram,
    token: &'a SearchToken,
    profile: &'a SearchProfile,
    result_batch: NonZeroUsize,
    skip_ids: Option<&'a BTreeSet<ItemId>>,
    priority: bool,
}

/// Returns `Ok(true)` after a scoring panic and `Err(())` if the event
/// channel closes. Each progress event borrows its item IDs through the same
/// immutable group instead of cloning one Arc per evaluated candidate.
fn evaluate_item_group(
    search: &WorkerSearch<'_>,
    items: Arc<[Arc<PreparedItem>]>,
    range: std::ops::Range<usize>,
    scratch: &mut ScoreScratch,
    events: &Sender<WorkerEvent>,
    gauge: &WorkerMemoryGauge,
) -> Result<bool, ()> {
    let dictionary_generation = search.program.dictionary_generation();
    let mut evaluations = Vec::with_capacity(search.result_batch.get());
    let mut batch_score_elapsed = Duration::ZERO;
    for index in range {
        if search.token.cancelled.load(Ordering::Acquire) {
            break;
        }
        if search
            .skip_ids
            .is_some_and(|ids| ids.contains(&items[index].id))
        {
            continue;
        }
        let score_started = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| {
            score_item_cancellable(
                scratch,
                search.program,
                &items[index],
                search.profile,
                search.token,
            )
        }));
        batch_score_elapsed += score_started.elapsed();
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                let _ = events.send(WorkerEvent::Failed {
                    query_revision: search.query_revision,
                    dictionary_generation,
                    priority: search.priority,
                    detail: "search worker panicked while evaluating an item".to_owned(),
                });
                return Ok(true);
            }
        };
        evaluations.push(Evaluation {
            item_index: index,
            result,
        });
        if evaluations.len() == search.result_batch.get() {
            gauge
                .scratch_capacity_bytes
                .store(scratch.retained_capacity_bytes(), Ordering::Release);
            events
                .send(WorkerEvent::Progress {
                    query_revision: search.query_revision,
                    dictionary_generation,
                    items: Arc::clone(&items),
                    evaluations: std::mem::take(&mut evaluations),
                    score_elapsed: std::mem::take(&mut batch_score_elapsed),
                })
                .map_err(|_| ())?;
        }
    }
    gauge
        .scratch_capacity_bytes
        .store(scratch.retained_capacity_bytes(), Ordering::Release);
    if !evaluations.is_empty() {
        events
            .send(WorkerEvent::Progress {
                query_revision: search.query_revision,
                dictionary_generation,
                items,
                evaluations,
                score_elapsed: batch_score_elapsed,
            })
            .map_err(|_| ())?;
    }
    Ok(false)
}

fn worker_loop(
    jobs: &Receiver<WorkerJob>,
    events: &Sender<WorkerEvent>,
    gauge: &WorkerMemoryGauge,
) {
    enum JobItems {
        Flat(Arc<[Arc<PreparedItem>]>, std::ops::Range<usize>),
        Chunks(Arc<ItemChunks>, std::ops::Range<usize>),
    }

    let mut scratch = ScoreScratch::default();
    while let Ok(job) = jobs.recv() {
        let (query_revision, program, job_items, token, profile, result_batch, skip_ids, priority) =
            match job {
                WorkerJob::Search {
                    query_revision,
                    program,
                    items,
                    range,
                    token,
                    profile,
                    result_batch,
                    skip_ids,
                    priority,
                } => (
                    query_revision,
                    program,
                    JobItems::Flat(items, range),
                    token,
                    profile,
                    result_batch,
                    skip_ids,
                    priority,
                ),
                WorkerJob::SearchChunks {
                    query_revision,
                    program,
                    chunks,
                    range,
                    token,
                    profile,
                    result_batch,
                    skip_ids,
                    priority,
                } => (
                    query_revision,
                    program,
                    JobItems::Chunks(chunks, range),
                    token,
                    profile,
                    result_batch,
                    skip_ids,
                    priority,
                ),
            };
        let search = WorkerSearch {
            query_revision,
            program: &program,
            token: &token,
            profile: &profile,
            result_batch,
            skip_ids: skip_ids.as_deref(),
            priority,
        };
        let failed = match job_items {
            JobItems::Flat(items, range) => {
                match evaluate_item_group(&search, items, range, &mut scratch, events, gauge) {
                    Ok(failed) => failed,
                    Err(()) => return,
                }
            }
            JobItems::Chunks(chunks, range) => {
                let mut failed = false;
                for index in range {
                    if token.cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    let items = Arc::clone(&chunks.chunks[index]);
                    let len = items.len();
                    match evaluate_item_group(&search, items, 0..len, &mut scratch, events, gauge) {
                        Ok(panicked) => {
                            if panicked {
                                failed = true;
                                break;
                            }
                        }
                        Err(()) => return,
                    }
                }
                failed
            }
        };
        if failed {
            continue;
        }
        if events
            .send(WorkerEvent::Done {
                query_revision,
                dictionary_generation: program.dictionary_generation(),
                priority,
            })
            .is_err()
        {
            return;
        }
    }
    gauge.scratch_capacity_bytes.store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    use crate::japanese::{Expansion, ExpansionError, LiteralOnly, StaticExpander};
    use crate::model::{FieldId, InterpretationKind};
    use crate::representation::{
        Confidence, OriginSpan, ProviderIdentity, RepresentationInput, RepresentationKind,
    };

    use super::*;

    #[test]
    fn asynchronous_input_handles_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}

        assert_send_sync::<Engine>();
        assert_send_sync::<Source>();
        assert_send_sync::<Producer>();
    }

    #[test]
    fn memory_diagnostics_tracks_retained_categories_and_atomic_staging() {
        let engine = Engine::new_indexed(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source("memory").expect("source");
        let provider = ProviderIdentity::new("fixture", "1", 1).expect("identity");
        source
            .upsert(Item::new("han").field("stem", "実行").representation(
                RepresentationInput::new(
                    RepresentationKind::ReadingRomaji,
                    "jikkou",
                    vec![OriginSpan::new(FieldId::new("stem"), 0, 0..6, 0..6)],
                    provider,
                    Confidence::CERTAIN,
                    1,
                ),
            ))
            .expect("original and reading");
        source.set_state(SourceState::Ready).expect("source ready");
        let initial = engine.memory_diagnostics().expect("memory after ingest");
        assert_eq!(initial.corpus_items, 1);
        assert_eq!(initial.staged_items, 0);
        assert!(initial.original_text_capacity_bytes > 0);
        assert!(initial.derived_text_capacity_bytes > 0);
        assert!(initial.prepared_char_capacity_bytes > 0);
        assert!(initial.origin_span_capacity_bytes > 0);
        assert!(initial.index_posting_payload_bytes > 0);
        assert_eq!(initial.dictionary_payload_bytes, Some(0));
        assert_eq!(initial.worker_scratch_capacity_bytes, 0);
        assert!(initial.worker_channel_slot_payload_bytes > 0);

        let replacement = source
            .begin_replace(ReplaceMode::Atomic)
            .expect("begin atomic");
        replacement
            .upsert(Item::new("new").field("stem", "a-new-value"))
            .expect("stage replacement");
        let staged = engine.memory_diagnostics().expect("memory while staged");
        assert_eq!(staged.corpus_items, 1);
        assert_eq!(staged.staged_items, 1);
        assert!(staged.original_text_capacity_bytes > initial.original_text_capacity_bytes);
        replacement.commit().expect("commit replacement");
        let committed = engine.memory_diagnostics().expect("memory after commit");
        assert_eq!(committed.corpus_items, 1);
        assert_eq!(committed.staged_items, 0);
        assert_eq!(committed.derived_text_capacity_bytes, 0);

        let revision = engine.set_query("new").expect("query");
        let snapshot = wait_complete(&engine, revision);
        assert_eq!(snapshot.results().len(), 1);
        let searched = engine.memory_diagnostics().expect("memory after search");
        assert!(searched.cache_entry_payload_bytes > committed.cache_entry_payload_bytes);
        assert!(searched.latest_snapshot_payload_bytes > 0);
        assert!(searched.worker_scratch_capacity_bytes > 0);
        let dictionary_revision = engine
            .replace_japanese_expander(StaticExpander::new().with(
                "new",
                "新",
                InterpretationKind::DictionaryExact,
            ))
            .expect("replace expander")
            .expect("active query recompiled");
        wait_complete(&engine, dictionary_revision);
        assert!(
            engine
                .memory_diagnostics()
                .expect("dictionary memory")
                .dictionary_payload_bytes
                .is_some_and(|bytes| bytes > 0)
        );
    }

    #[derive(Debug, Clone)]
    struct ControlledExpander {
        started: Arc<Barrier>,
        release: Arc<AtomicBool>,
    }

    impl JapaneseExpander for ControlledExpander {
        fn expand(
            &self,
            term: &str,
            emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        ) -> Result<(), ExpansionError> {
            if term == "slow" {
                self.started.wait();
                while !self.release.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                let _ = emit(Expansion::borrowed("遅い", InterpretationKind::Kana));
            }
            Ok(())
        }
    }

    #[test]
    fn newer_query_cancels_compilation_before_the_coordinator_dequeues_it() {
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(AtomicBool::new(false));
        let engine = Engine::new(
            EngineConfig::default(),
            ControlledExpander {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            },
        )
        .expect("engine");

        let slow = engine.submit_query("slow").expect("submit slow query");
        started.wait();

        let fast = engine.submit_query("fast").expect("submit fast query");
        release.store(true, Ordering::Release);

        assert!(matches!(
            slow.wait(),
            Err(EngineError::Compile(CompileError::Cancelled))
        ));
        let revision = fast.wait().expect("latest query");
        assert_eq!(wait_complete(&engine, revision).query_revision(), revision);
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn query_invalidation_waits_for_an_in_progress_snapshot_assignment() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let publication = engine.inner.latest.write().expect("publication lock");
        let before = engine.inner.query_requests.load(Ordering::Acquire);
        let (started_tx, started_rx) = bounded(1);
        let (finished_tx, finished_rx) = bounded(1);
        let submitting = engine.clone();
        let task = thread::spawn(move || {
            started_tx.send(()).expect("signal attempt");
            let request = submitting.supersede_query().expect("new request");
            finished_tx.send(request).expect("signal invalidation");
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("submission attempted");
        assert!(
            matches!(
                finished_rx.recv_timeout(Duration::from_millis(20)),
                Err(crossbeam_channel::RecvTimeoutError::Timeout)
            ),
            "a new request cannot invalidate an unfinished Arc assignment"
        );
        assert_eq!(engine.inner.query_requests.load(Ordering::Acquire), before);
        drop(publication);
        assert_eq!(
            finished_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("request released"),
            before.wrapping_add(1)
        );
        task.join().expect("submitter thread");
        engine.shutdown().expect("shutdown");
    }

    fn wait_complete(engine: &Engine, revision: QueryRevision) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = engine.latest_snapshot().expect("snapshot");
            if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "search timed out");
            thread::yield_now();
        }
    }

    #[test]
    fn progress_publication_reuses_evidence_until_item_query_or_dictionary_changes() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("files").expect("source");
        source
            .upsert(Item::new("one").field("title", "alpha"))
            .expect("initial item");
        let revision = engine.set_query("alpha").expect("query");
        let first = wait_complete(&engine, revision);
        assert_eq!(first.results().len(), 1);
        assert_eq!(first.results()[0].highlights()[0].byte_range(), &(0..5));

        let state_revision = source.set_state(SourceState::Ready).expect("ready");
        let progress = engine.latest_snapshot().expect("progress snapshot");
        assert!(progress.sequence() > first.sequence());
        assert!(progress.store_revision() >= state_revision);
        assert_eq!(progress.diagnostics().trace_cache_hits, 1);
        assert_eq!(progress.diagnostics().trace_cache_misses, 0);
        assert!(Arc::ptr_eq(
            &first.0.results[0].highlights,
            &progress.0.results[0].highlights
        ));
        assert!(Arc::ptr_eq(
            &first.0.results[0].evidence,
            &progress.0.results[0].evidence
        ));

        let update = source
            .upsert(Item::new("one").field("title", "xxalpha"))
            .expect("updated item");
        let deadline = Instant::now() + Duration::from_secs(5);
        let updated = loop {
            let snapshot = engine.latest_snapshot().expect("updated snapshot");
            if snapshot.store_revision() >= update.store_revision
                && snapshot.coverage() == Coverage::Complete
                && snapshot.results().len() == 1
                && snapshot.results()[0].item_revision() != first.results()[0].item_revision()
            {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "item update timed out");
            thread::yield_now();
        };
        assert_eq!(updated.results()[0].highlights()[0].byte_range(), &(2..7));
        assert!(!Arc::ptr_eq(
            &progress.0.results[0].highlights,
            &updated.0.results[0].highlights
        ));

        let repeated_query = engine.set_query("alp").expect("new query generation");
        assert_ne!(repeated_query, revision);
        let queried = wait_complete(&engine, repeated_query);
        assert!(!Arc::ptr_eq(
            &updated.0.results[0].evidence,
            &queried.0.results[0].evidence
        ));

        let replaced = engine
            .replace_japanese_expander(StaticExpander::new())
            .expect("replace dictionary")
            .expect("active query recompiled");
        let new_dictionary = wait_complete(&engine, replaced);
        assert!(!Arc::ptr_eq(
            &queried.0.results[0].evidence,
            &new_dictionary.0.results[0].evidence
        ));
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn failed_trace_is_retried_and_its_limitation_disappears_after_success() {
        let (_commands_tx, commands_rx) = bounded(1);
        let (_controls_tx, controls_rx) = bounded(1);
        let latest = Arc::new(RwLock::new(Arc::new(SnapshotData {
            session_id: SessionId::new(1),
            query_revision: QueryRevision::new(0),
            store_revision: StoreRevision::new(0),
            sequence: SnapshotSequence::new(0),
            results: Vec::new(),
            known_items: 0,
            evaluated_items: 0,
            matched_items: 0,
            coverage: Coverage::Complete,
            source_states: Vec::new(),
            representation_states: Vec::new(),
            limitations: Vec::new(),
            versions: crate::model::VersionStamp::new(StoreRevision::new(0), 0),
            diagnostics: SearchDiagnostics::default(),
        })));
        let config = EngineConfig {
            worker_count: NonZeroUsize::new(1).expect("non-zero"),
            ..EngineConfig::default()
        };
        let compiler = QueryCompiler::new(StaticExpander::new())
            .normalization(config.normalization)
            .costs(config.profile.costs())
            .limits(config.query_limits);
        let mut coordinator = Coordinator::new(
            commands_rx,
            controls_rx,
            Arc::clone(&latest),
            Arc::new(AtomicU64::new(0)),
            compiler,
            config,
            false,
        );
        let source = SourceId::new("files");
        let epoch = coordinator
            .store
            .create_source(source.clone())
            .expect("source");
        let change = coordinator
            .store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(Item::new("one").field("title", "alpha")),
                coordinator.config.normalization,
            )
            .expect("item");
        coordinator.apply_change(change);
        let item = coordinator
            .store
            .get(&ItemId::new(source, "one"))
            .expect("prepared item")
            .clone();
        coordinator.start_query(coordinator.compiler.compile("alpha").expect("query"));

        coordinator.insert_cached_evaluation(&item, CacheOutcome::Matched(Score::new(u32::MAX)));
        coordinator.publish();
        let failed = latest.read().expect("failed snapshot").clone();
        assert!(failed.results.is_empty());
        assert_eq!(failed.diagnostics.trace_cache_misses, 1);
        assert!(
            failed
                .limitations
                .iter()
                .any(|limitation| matches!(limitation, Limitation::ResourceLimit { .. }))
        );
        assert!(coordinator.trace_cache.is_empty());

        let score = score_item_cancellable(
            &mut ScoreScratch::default(),
            &coordinator.active.as_ref().expect("active").program,
            &item,
            &coordinator.profile,
            &*coordinator.active.as_ref().expect("active").token,
        )
        .expect("score")
        .expect("match");
        coordinator.insert_cached_evaluation(&item, CacheOutcome::Matched(score));
        coordinator.publish();
        let recovered = latest.read().expect("recovered snapshot").clone();
        assert_eq!(recovered.results.len(), 1);
        assert_eq!(recovered.diagnostics.trace_cache_misses, 1);
        assert!(recovered.limitations.is_empty());
        assert_eq!(coordinator.trace_cache.len(), 1);

        coordinator.publish();
        let reused = latest.read().expect("reused snapshot").clone();
        assert_eq!(reused.diagnostics.trace_cache_hits, 1);
        assert_eq!(reused.diagnostics.trace_cache_misses, 0);
        assert!(reused.limitations.is_empty());
    }

    #[test]
    fn changing_result_limit_reveals_the_next_ranked_items_without_restarting_query() {
        let engine = Engine::new(
            EngineConfig {
                result_limit: NonZeroUsize::new(10).expect("non-zero"),
                ..EngineConfig::default()
            },
            StaticExpander::new(),
        )
        .expect("engine");
        let source = engine.create_source("files").expect("source");
        let batch = (0..30).fold(Batch::new(), |batch, index| {
            batch.upsert(
                Item::new(format!("item-{index:03}")).field("title", format!("project-{index:03}")),
            )
        });
        source.apply_batch(batch).expect("ranked candidates");
        let revision = engine.set_query("project").expect("query");
        let first = wait_complete(&engine, revision);
        assert_eq!(first.matched_items(), 30);
        assert_eq!(first.results().len(), 10);

        engine
            .set_result_limit(NonZeroUsize::new(20).expect("non-zero"))
            .expect("expand display");
        let expanded = engine.latest_snapshot().expect("expanded snapshot");
        assert_eq!(expanded.query_revision(), revision);
        assert_eq!(expanded.coverage(), Coverage::Complete);
        assert!(expanded.sequence() > first.sequence());
        assert_eq!(expanded.results().len(), 20);
        assert_eq!(
            expanded.diagnostics().trace_cache_hits + expanded.diagnostics().trace_cache_misses,
            20
        );
        assert!(expanded.diagnostics().trace_cache_hits >= 10);
        assert!(expanded.diagnostics().trace_cache_misses <= 10);
        for (before, after) in first.results().iter().zip(expanded.results()) {
            assert_eq!(before.item_id(), after.item_id());
            assert_eq!(before.score(), after.score());
        }
        assert!(Arc::ptr_eq(
            &first.0.results[0].evidence,
            &expanded.0.results[0].evidence
        ));

        engine
            .set_result_limit(NonZeroUsize::new(10).expect("non-zero"))
            .expect("shrink display");
        let shrunk = engine.latest_snapshot().expect("shrunk snapshot");
        assert_eq!(shrunk.query_revision(), revision);
        assert_eq!(shrunk.results().len(), 10);
        assert_eq!(expanded.results().len(), 20, "old Snapshot is immutable");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn old_snapshot_and_item_revision_remain_immutable() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("files").expect("source");
        source
            .upsert(Item::new("one").field("title", "alpha"))
            .expect("upsert");
        let revision = engine.set_query("alpha").expect("query");
        let old = wait_complete(&engine, revision);
        let old_revision = old.results()[0].item_revision();
        source
            .upsert(Item::new("one").field("title", "beta"))
            .expect("update");
        let current = wait_complete(&engine, revision);
        assert_eq!(old.results()[0].field_value("title", 0), Some("alpha"));
        assert_eq!(old.results()[0].item_revision(), old_revision);
        assert!(current.results().is_empty());
        assert!(
            !engine
                .validate_item(old.results()[0].item_id(), old_revision)
                .expect("validate")
        );
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn batch_revision_tickets_track_upserts_across_update_delete_and_epoch_advance() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("files").expect("source");
        let stale_producer = source.producer();
        let (first_ack, first_epoch, first_tickets) = source
            .apply_batch_with_item_revisions(
                Batch::new()
                    .upsert(Item::new("a").field("title", "alpha"))
                    .upsert(Item::new("b").field("title", "beta")),
            )
            .expect("initial batch");
        assert_eq!(first_epoch, stale_producer.epoch());
        assert_eq!(first_tickets.len(), 2);
        let (a_id, a_old_revision) = &first_tickets[0];
        let (b_id, b_revision) = &first_tickets[1];
        assert_eq!(a_id.key(), "a");
        assert_eq!(b_id.key(), "b");
        assert_ne!(a_old_revision, b_revision);
        assert_ne!(a_old_revision.get(), first_ack.store_revision.get());
        assert!(
            engine
                .validate_item(a_id, *a_old_revision)
                .expect("validate a")
        );
        assert!(engine.validate_item(b_id, *b_revision).expect("validate b"));

        let current_producer = source.advance_epoch().expect("advance epoch");
        assert_ne!(current_producer.epoch(), first_epoch);
        assert!(matches!(
            stale_producer.upsert(Item::new("late").field("title", "late")),
            Err(EngineError::Store(StoreError::StaleEpoch { .. }))
        ));
        let (second_ack, second_epoch, second_tickets) = source
            .apply_batch_with_item_revisions(
                Batch::new()
                    .upsert(Item::new("a").field("title", "updated"))
                    .remove("b"),
            )
            .expect("update and delete batch");
        assert_eq!(second_epoch, current_producer.epoch());
        assert!(second_ack.store_revision > first_ack.store_revision);
        assert_eq!(second_tickets.len(), 1, "removal has no revision ticket");
        let (updated_a_id, updated_a_revision) = &second_tickets[0];
        assert_eq!(updated_a_id, a_id);
        assert_ne!(updated_a_revision, a_old_revision);
        assert!(
            !engine
                .validate_item(a_id, *a_old_revision)
                .expect("validate old a")
        );
        assert!(
            !engine
                .validate_item(b_id, *b_revision)
                .expect("validate removed b")
        );
        assert!(
            engine
                .validate_item(updated_a_id, *updated_a_revision)
                .expect("validate updated a")
        );
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn stale_producer_and_old_query_results_are_rejected() {
        let expander =
            StaticExpander::new().with("kensaku", "検索", InterpretationKind::DictionaryExact);
        let engine = Engine::new(EngineConfig::default(), expander).expect("engine");
        let source = engine.create_source("files").expect("source");
        let stale = source.producer();
        let current = source.advance_epoch().expect("epoch");
        assert!(
            stale
                .upsert(Item::new("old").field("title", "old"))
                .is_err()
        );
        current
            .upsert(Item::new("new").field("title", "検索メモ"))
            .expect("upsert");
        let first = engine.set_query("no-match").expect("query");
        let second = engine.set_query("kensaku").expect("query");
        assert!(second > first);
        let snapshot = wait_complete(&engine, second);
        assert_eq!(snapshot.results().len(), 1);
        assert_eq!(snapshot.results()[0].item_id().key(), "new");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn coordinator_rejects_controlled_late_worker_results() {
        let (_commands_tx, commands_rx) = bounded(1);
        let (_controls_tx, controls_rx) = bounded(1);
        let latest = Arc::new(RwLock::new(Arc::new(SnapshotData {
            session_id: SessionId::new(1),
            query_revision: QueryRevision::new(0),
            store_revision: StoreRevision::new(0),
            sequence: SnapshotSequence::new(0),
            results: Vec::new(),
            known_items: 0,
            evaluated_items: 0,
            matched_items: 0,
            coverage: Coverage::Complete,
            source_states: Vec::new(),
            representation_states: Vec::new(),
            limitations: Vec::new(),
            versions: crate::model::VersionStamp::new(StoreRevision::new(0), 0),
            diagnostics: SearchDiagnostics::default(),
        })));
        let requests = Arc::new(AtomicU64::new(0));
        let config = EngineConfig {
            worker_count: NonZeroUsize::new(1).expect("non-zero"),
            ..EngineConfig::default()
        };
        let compiler = QueryCompiler::new(StaticExpander::new())
            .normalization(config.normalization)
            .costs(config.profile.costs())
            .limits(config.query_limits);
        let mut coordinator = Coordinator::new(
            commands_rx,
            controls_rx,
            latest,
            requests,
            compiler,
            config,
            false,
        );

        let source = SourceId::new("files");
        let epoch = coordinator
            .store
            .create_source(source.clone())
            .expect("source");
        let mut initial = coordinator
            .store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(Item::new("item").field("title", "alpha")),
                coordinator.config.normalization,
            )
            .expect("initial item")
            .changed;
        let old_item = initial.pop().expect("prepared item");

        let old_program = coordinator.compiler.compile("alpha").expect("old query");
        let old_generation = old_program.dictionary_generation();
        let old_query = coordinator.start_query(old_program);
        let current_program = coordinator.compiler.compile("beta").expect("current query");
        let current_generation = current_program.dictionary_generation();
        let current_query = coordinator.start_query(current_program);

        coordinator.handle_event(WorkerEvent::Progress {
            query_revision: old_query,
            dictionary_generation: old_generation,
            items: Arc::from([Arc::clone(&old_item)]),
            evaluations: vec![Evaluation {
                item_index: 0,
                result: Ok(Some(Score::new(0))),
            }],
            score_elapsed: Duration::ZERO,
        });
        assert!(
            coordinator.cache.is_empty(),
            "old query result was accepted"
        );

        let mut updated = coordinator
            .store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new().upsert(Item::new("item").field("title", "beta")),
                coordinator.config.normalization,
            )
            .expect("updated item")
            .changed;
        let current_item = updated.pop().expect("updated prepared item");
        coordinator.handle_event(WorkerEvent::Progress {
            query_revision: current_query,
            dictionary_generation: current_generation,
            items: Arc::from([old_item]),
            evaluations: vec![Evaluation {
                item_index: 0,
                result: Ok(Some(Score::new(0))),
            }],
            score_elapsed: Duration::ZERO,
        });
        assert!(
            coordinator.cache.is_empty(),
            "old item revision result was accepted"
        );

        coordinator.handle_event(WorkerEvent::Progress {
            query_revision: current_query,
            dictionary_generation: current_generation,
            items: Arc::from([Arc::clone(&current_item)]),
            evaluations: vec![Evaluation {
                item_index: 0,
                result: Ok(Some(Score::new(0))),
            }],
            score_elapsed: Duration::ZERO,
        });
        assert_eq!(
            coordinator
                .cache
                .get(&current_item.id)
                .map(|entry| entry.item_revision),
            Some(current_item.revision)
        );
    }

    #[test]
    fn replacing_the_expander_recompiles_the_active_query() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("files").expect("source");
        source
            .upsert(Item::new("tokyo").field("title", "東京"))
            .expect("upsert");
        let before = engine.set_query("tokyo").expect("query");
        assert!(wait_complete(&engine, before).results().is_empty());

        let after = engine
            .replace_japanese_expander(StaticExpander::new().with(
                "tokyo",
                "東京",
                InterpretationKind::DictionaryExact,
            ))
            .expect("replace expander")
            .expect("active query was recompiled");
        assert!(after > before);
        let snapshot = wait_complete(&engine, after);
        assert_eq!(snapshot.results()[0].item_id().key(), "tokyo");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn deleting_top_result_promotes_cached_next_item() {
        let engine = Engine::new(
            EngineConfig {
                result_limit: NonZeroUsize::new(1).expect("non-zero"),
                ..EngineConfig::default()
            },
            StaticExpander::new(),
        )
        .expect("engine");
        let source = engine.create_source("files").expect("source");
        source
            .apply_batch(
                Batch::new()
                    .upsert(Item::new("a").field("title", "alpha"))
                    .upsert(Item::new("b").field("title", "alphabet")),
            )
            .expect("batch");
        let revision = engine.set_query("alpha").expect("query");
        let snapshot = wait_complete(&engine, revision);
        assert_eq!(snapshot.results()[0].item_id().key(), "a");
        source.remove("a").expect("remove");
        let snapshot = wait_complete(&engine, revision);
        assert_eq!(snapshot.results()[0].item_id().key(), "b");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn replacement_rolls_epoch_so_old_producer_stays_stale_after_commit() {
        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("files").expect("source");
        let stale = source.producer();
        stale
            .upsert(Item::new("old").field("title", "old"))
            .expect("upsert");
        let replacement = source
            .begin_replace(ReplaceMode::Atomic)
            .expect("begin replacement");
        replacement
            .upsert(Item::new("new").field("title", "new"))
            .expect("stage");
        replacement.commit().expect("commit");
        assert!(
            stale
                .upsert(Item::new("late").field("title", "late"))
                .is_err()
        );
        let revision = engine.set_query("").expect("query");
        let snapshot = wait_complete(&engine, revision);
        assert_eq!(snapshot.known_items(), 1);
        assert_eq!(snapshot.results()[0].item_id().key(), "new");
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn removing_an_item_removes_its_resource_limitation() {
        let engine = Engine::new(
            EngineConfig {
                query_limits: crate::QueryLimits {
                    max_dp_cells: 1,
                    ..crate::QueryLimits::default()
                },
                ..EngineConfig::default()
            },
            StaticExpander::new(),
        )
        .expect("engine");
        let source = engine.create_source("files").expect("source");
        source
            .upsert(Item::new("large").field("title", "alpha"))
            .expect("upsert");
        let revision = engine.set_query("a").expect("query");
        let deadline = Instant::now() + Duration::from_secs(5);
        let limited = loop {
            let snapshot = engine.latest_snapshot().expect("snapshot");
            if snapshot.query_revision() == revision && !snapshot.limitations().is_empty() {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "limitation was not published");
            thread::yield_now();
        };
        assert_eq!(limited.coverage(), Coverage::Complete);
        assert_eq!(limited.evaluated_items(), 1);

        source.remove("large").expect("remove");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = engine.latest_snapshot().expect("snapshot");
            if snapshot.sequence() > limited.sequence() {
                assert!(snapshot.limitations().is_empty());
                break;
            }
            assert!(Instant::now() < deadline, "removal was not published");
            thread::yield_now();
        }
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn top_k_selection_matches_the_full_ranking_prefix() {
        fn ranked_keys(limit: usize) -> Vec<String> {
            let engine = Engine::new(
                EngineConfig {
                    result_limit: NonZeroUsize::new(limit).expect("non-zero"),
                    ..EngineConfig::default()
                },
                StaticExpander::new(),
            )
            .expect("engine");
            let source = engine.create_source("files").expect("source");
            source
                .apply_batch(
                    Batch::new()
                        .upsert(Item::new("exact").field("title", "abc"))
                        .upsert(Item::new("boundary").field("title", "A Big Component"))
                        .upsert(Item::new("gap").field("title", "a___b___c"))
                        .upsert(Item::new("leading").field("title", "zzabc"))
                        .upsert(Item::new("miss").field("title", "acb")),
                )
                .expect("batch");
            let revision = engine.set_query("abc").expect("query");
            let snapshot = wait_complete(&engine, revision);
            let keys = snapshot
                .results()
                .iter()
                .map(|result| result.item_id().key_utf8().expect("UTF-8 key").to_owned())
                .collect();
            engine.shutdown().expect("shutdown");
            keys
        }

        let full = ranked_keys(10);
        let limited = ranked_keys(2);
        assert_eq!(limited, full[..2]);
    }

    #[test]
    fn rank_hint_breaks_only_equal_score_ties() {
        fn ranked_keys(items: impl IntoIterator<Item = Item>, query: &str) -> Vec<String> {
            let engine = Engine::new(
                EngineConfig {
                    result_limit: NonZeroUsize::new(10).expect("non-zero"),
                    ..EngineConfig::default()
                },
                StaticExpander::new(),
            )
            .expect("engine");
            let source = engine.create_source("rank-hint").expect("source");
            source
                .apply_batch(items.into_iter().fold(Batch::new(), Batch::upsert))
                .expect("batch");
            source.set_state(SourceState::Ready).expect("source ready");
            let revision = engine.set_query(query).expect("query");
            let keys = wait_complete(&engine, revision)
                .results()
                .iter()
                .map(|result| {
                    result
                        .item_id()
                        .key_utf8()
                        .expect("UTF-8 fixture key")
                        .to_owned()
                })
                .collect();
            engine.shutdown().expect("shutdown");
            keys
        }

        let baseline = ranked_keys(
            [
                Item::new("a").field("title", "target"),
                Item::new("z").field("title", "target"),
            ],
            "target",
        );
        assert_eq!(baseline, ["a", "z"]);

        let contextual = ranked_keys(
            [
                Item::new("a").field("title", "target"),
                Item::new("z").field("title", "target").rank_hint(i64::MAX),
            ],
            "target",
        );
        assert_eq!(contextual, ["z", "a"]);

        let tier_guard = ranked_keys(
            [
                Item::new("a-prefix")
                    .field("title", "target report")
                    .rank_hint(i64::MAX),
                Item::new("z-exact")
                    .field("title", "target")
                    .rank_hint(i64::MIN),
            ],
            "target",
        );
        assert_eq!(tier_guard, ["z-exact", "a-prefix"]);

        let numeric_guard = ranked_keys(
            [
                Item::new("a-wrong")
                    .field("title", "20mg")
                    .rank_hint(i64::MAX),
                Item::new("z-exact")
                    .field("title", "2mg")
                    .rank_hint(i64::MIN),
            ],
            "2mg",
        );
        assert_eq!(numeric_guard, ["z-exact"]);
    }

    #[test]
    fn query_extension_reuses_previous_matches_only_as_bounded_priority() {
        let engine = Engine::new(
            EngineConfig {
                result_limit: NonZeroUsize::new(10).expect("non-zero"),
                worker_count: NonZeroUsize::new(1).expect("non-zero"),
                snapshot_batch: NonZeroUsize::new(1_024).expect("non-zero"),
                query_extension_priority_limit: 1,
                ..EngineConfig::default()
            },
            StaticExpander::new(),
        )
        .expect("engine");
        let source = engine.create_source("query-reuse").expect("source");
        let mut batch = Batch::new();
        for index in 0..2_000 {
            batch = batch.upsert(
                Item::new(format!("noise-{index:05}"))
                    .field("title", format!("unrelated-{index:05}")),
            );
        }
        batch = batch.upsert(Item::new("zz-target").field("title", "needlex"));
        source.apply_batch(batch).expect("batch");
        source.set_state(SourceState::Ready).expect("source ready");

        let prefix = engine.set_query("needle").expect("prefix query");
        let prefix_complete = wait_complete(&engine, prefix);
        assert_eq!(prefix_complete.results().len(), 1);

        let subscription = engine.subscribe().expect("subscription");
        let extension = engine.set_query("needlex").expect("extension query");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_priority_snapshot = false;
        let extension_complete = loop {
            let snapshot = engine.latest_snapshot().expect("snapshot");
            if snapshot.query_revision() == extension {
                if matches!(snapshot.coverage(), Coverage::Partial { .. })
                    && snapshot
                        .results()
                        .first()
                        .is_some_and(|result| result.item_id().key_utf8() == Some("zz-target"))
                {
                    saw_priority_snapshot = true;
                }
                if snapshot.coverage() == Coverage::Complete {
                    break snapshot;
                }
            }
            assert!(Instant::now() < deadline, "extension search timed out");
            subscription
                .recv_timeout(Duration::from_millis(100))
                .expect("notification");
        };
        assert!(saw_priority_snapshot);
        assert_eq!(extension_complete.results().len(), 1);
        assert_eq!(
            extension_complete
                .diagnostics()
                .query_extension_priority_items,
            1
        );

        let unrelated = engine.set_query("other").expect("unrelated query");
        let unrelated_complete = wait_complete(&engine, unrelated);
        assert_eq!(
            unrelated_complete
                .diagnostics()
                .query_extension_priority_items,
            0
        );
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn every_live_update_matches_a_fresh_full_ranking_and_promotes_the_next_item() {
        fn item(key: &str, title: &str, hint: i64) -> Item {
            Item::new(key).field("title", title).rank_hint(hint)
        }

        fn summary(snapshot: &Snapshot) -> Vec<(String, Score)> {
            snapshot
                .results()
                .iter()
                .map(|result| {
                    (
                        result.item_id().key_utf8().expect("UTF-8 key").to_owned(),
                        result.score(),
                    )
                })
                .collect()
        }

        fn check(
            engine: &Engine,
            revision: QueryRevision,
            store_revision: StoreRevision,
            expected: &BTreeMap<String, (String, i64)>,
        ) -> Vec<(String, Score)> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let actual = loop {
                let snapshot = engine.latest_snapshot().expect("live snapshot");
                if snapshot.query_revision() == revision
                    && snapshot.store_revision() >= store_revision
                    && snapshot.coverage() == Coverage::Complete
                    && snapshot.evaluated_items() == expected.len()
                {
                    break snapshot;
                }
                assert!(Instant::now() < deadline, "live update timed out");
                thread::yield_now();
            };
            let oracle = Engine::new(
                EngineConfig {
                    result_limit: NonZeroUsize::new(2).expect("non-zero"),
                    ..EngineConfig::default()
                },
                StaticExpander::new(),
            )
            .expect("full-scan oracle");
            let source = oracle.create_source("files").expect("oracle source");
            let batch = expected
                .iter()
                .fold(Batch::new(), |batch, (key, (title, hint))| {
                    batch.upsert(item(key, title, *hint))
                });
            source.apply_batch(batch).expect("oracle corpus");
            let oracle_revision = oracle.set_query("ab").expect("oracle query");
            let full = wait_complete(&oracle, oracle_revision);
            assert_eq!(actual.evaluated_items(), full.evaluated_items());
            assert_eq!(actual.matched_items(), full.matched_items());
            assert_eq!(actual.limitations(), full.limitations());
            let actual_results = summary(&actual);
            assert_eq!(actual_results, summary(&full));
            oracle.shutdown().expect("oracle shutdown");
            actual_results
        }

        let engine = Engine::new_indexed(
            EngineConfig {
                result_limit: NonZeroUsize::new(2).expect("non-zero"),
                ..EngineConfig::default()
            },
            StaticExpander::new(),
        )
        .expect("live engine");
        let source = engine.create_source("files").expect("live source");
        let mut expected = BTreeMap::from([
            ("a".to_owned(), ("ab".to_owned(), 0)),
            ("b".to_owned(), ("ab".to_owned(), 0)),
            ("c".to_owned(), ("ab".to_owned(), 0)),
            ("d".to_owned(), ("zz".to_owned(), 0)),
        ]);
        let initial = expected
            .iter()
            .fold(Batch::new(), |batch, (key, (title, hint))| {
                batch.upsert(item(key, title, *hint))
            });
        let ack = source.apply_batch(initial).expect("initial corpus");
        let revision = engine.set_query("ab").expect("live query");
        assert_eq!(
            check(&engine, revision, ack.store_revision, &expected)
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );

        let ack = source.remove("a").expect("remove top item");
        expected.remove("a");
        assert_eq!(
            check(&engine, revision, ack.store_revision, &expected)
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["b", "c"]
        );

        for (key, title, hint) in [
            ("b", "zz", 0),
            ("e", "ab", 5),
            ("c", "ab", 10),
            ("c", "ab", 10),
        ] {
            let ack = source.upsert(item(key, title, hint)).expect("live update");
            expected.insert(key.to_owned(), (title.to_owned(), hint));
            check(&engine, revision, ack.store_revision, &expected);
        }
        let ack = source.remove("e").expect("remove ranked item");
        expected.remove("e");
        check(&engine, revision, ack.store_revision, &expected);
        engine.shutdown().expect("live shutdown");
    }

    #[test]
    fn generated_updates_match_a_fresh_map_and_full_search() {
        fn result_summary(snapshot: &Snapshot) -> Vec<(String, u32)> {
            snapshot
                .results()
                .iter()
                .map(|result| {
                    (
                        result.item_id().key_utf8().expect("UTF-8 key").to_owned(),
                        result.score().cost(),
                    )
                })
                .collect()
        }

        fn reference(expected: &BTreeMap<String, String>, query: &str) -> Vec<(String, u32)> {
            let engine =
                Engine::new(EngineConfig::default(), StaticExpander::new()).expect("reference");
            let source = engine.create_source("items").expect("source");
            let batch = expected.iter().fold(Batch::new(), |batch, (key, value)| {
                batch.upsert(Item::new(key.clone()).field("title", value.clone()))
            });
            source.apply_batch(batch).expect("reference batch");
            let revision = engine.set_query(query).expect("reference query");
            let summary = result_summary(&wait_complete(&engine, revision));
            engine.shutdown().expect("reference shutdown");
            summary
        }

        let engine = Engine::new(EngineConfig::default(), StaticExpander::new()).expect("engine");
        let source = engine.create_source("items").expect("source");
        let mut expected = BTreeMap::<String, String>::new();
        let values = ["alpha", "alphabet", "beta", "gamma", "A Big Component"];
        let queries = ["a", "abc", "bt"];
        let mut random = 0x5eed_u64;

        for step in 0..96 {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let key = format!("item-{}", (random >> 32) % 24);
            if random & 3 == 0 {
                source.remove(key.clone()).expect("remove");
                expected.remove(&key);
            } else {
                let value = values[((random >> 40) as usize) % values.len()].to_owned();
                source
                    .upsert(Item::new(key.clone()).field("title", value.clone()))
                    .expect("upsert");
                expected.insert(key, value);
            }

            if step % 12 == 11 {
                let query = queries[(step / 12) % queries.len()];
                let revision = engine.set_query(query).expect("query");
                let incremental = result_summary(&wait_complete(&engine, revision));
                assert_eq!(incremental, reference(&expected, query), "step {step}");
            }
        }
        engine.shutdown().expect("shutdown");
    }

    #[test]
    fn indexed_priority_completion_publishes_before_the_complete_scan() {
        let (_commands_tx, commands_rx) = bounded(1);
        let (_controls_tx, controls_rx) = bounded(1);
        let latest = Arc::new(RwLock::new(Arc::new(SnapshotData {
            session_id: SessionId::new(1),
            query_revision: QueryRevision::new(0),
            store_revision: StoreRevision::new(0),
            sequence: SnapshotSequence::new(0),
            results: Vec::new(),
            known_items: 0,
            evaluated_items: 0,
            matched_items: 0,
            coverage: Coverage::Complete,
            source_states: Vec::new(),
            representation_states: Vec::new(),
            limitations: Vec::new(),
            versions: crate::model::VersionStamp::new(StoreRevision::new(0), 0),
            diagnostics: SearchDiagnostics::default(),
        })));
        let config = EngineConfig {
            worker_count: NonZeroUsize::MIN,
            snapshot_batch: NonZeroUsize::MIN,
            ..EngineConfig::default()
        };
        let compiler = QueryCompiler::new(StaticExpander::new())
            .normalization(config.normalization)
            .costs(config.profile.costs())
            .limits(config.query_limits);
        let mut coordinator = Coordinator::new(
            commands_rx,
            controls_rx,
            Arc::clone(&latest),
            Arc::new(AtomicU64::new(0)),
            compiler,
            config,
            true,
        );
        let source = SourceId::new("files");
        let epoch = coordinator
            .store
            .create_source(source.clone())
            .expect("source");
        let change = coordinator
            .store
            .apply_batch(
                &source,
                epoch,
                None,
                Batch::new()
                    .upsert(Item::new("a").field("stem", "alpha"))
                    .upsert(Item::new("b").field("stem", "an implausibly long gap to target"))
                    .upsert(Item::new("z").field("stem", "target")),
                coordinator.config.normalization,
            )
            .expect("batch");
        coordinator.apply_change(change);
        let revision =
            coordinator.start_query(coordinator.compiler.compile("target").expect("query"));
        assert!(
            coordinator.job_backlog.len() >= 2,
            "complement was not scheduled"
        );

        let mut scheduled = std::collections::BTreeSet::new();
        for job in &coordinator.job_backlog {
            let mut check = |item: &Arc<PreparedItem>, skip_ids: &Option<Arc<BTreeSet<ItemId>>>| {
                if !skip_ids.as_ref().is_some_and(|ids| ids.contains(&item.id)) {
                    assert!(
                        scheduled.insert(item.id.clone()),
                        "candidate scheduled twice"
                    );
                }
            };
            match job {
                WorkerJob::Search {
                    items,
                    range,
                    skip_ids,
                    ..
                } => {
                    for item in &items[range.clone()] {
                        check(item, skip_ids);
                    }
                }
                WorkerJob::SearchChunks {
                    chunks,
                    range,
                    skip_ids,
                    ..
                } => {
                    for chunk in &chunks.chunks[range.clone()] {
                        for item in chunk.iter() {
                            check(item, skip_ids);
                        }
                    }
                }
            }
        }
        assert_eq!(scheduled.len(), coordinator.store.len());
        let WorkerJob::Search {
            items: priority_items,
            range: priority_range,
            priority: is_priority,
            ..
        } = coordinator.job_backlog.front().expect("priority job")
        else {
            panic!("first job must contain priority items");
        };
        assert_eq!(
            priority_items[priority_range.start].id.key_utf8(),
            Some("z")
        );
        assert!(*is_priority);
        assert_eq!(
            coordinator
                .active
                .as_ref()
                .expect("active")
                .pending_priority_jobs,
            1
        );

        // Simulate an earlier progress publication from a different fragment.
        // The priority result is accepted inside the 16 ms interval, then its
        // job completion must force the complete priority set to a Snapshot.
        {
            let active = coordinator.active.as_mut().expect("active");
            active.published_progress = true;
            active.next_progress_items = usize::MAX;
        }
        coordinator.last_publish = Instant::now();
        let priority_item = Arc::clone(&priority_items[priority_range.start]);
        let mut scratch = ScoreScratch::default();
        let score = score_item_cancellable(
            &mut scratch,
            &coordinator.active.as_ref().expect("active").program,
            &priority_item,
            &coordinator.profile,
            &*coordinator.active.as_ref().expect("active").token,
        )
        .expect("score")
        .expect("match");
        let generation = coordinator
            .active
            .as_ref()
            .expect("active")
            .program
            .dictionary_generation();
        coordinator.handle_event(WorkerEvent::Progress {
            query_revision: revision,
            dictionary_generation: generation,
            items: Arc::from([priority_item]),
            evaluations: vec![Evaluation {
                item_index: 0,
                result: Ok(Some(score)),
            }],
            score_elapsed: Duration::ZERO,
        });
        assert!(latest.read().expect("snapshot lock").results.is_empty());
        coordinator.handle_event(WorkerEvent::Done {
            query_revision: revision,
            dictionary_generation: generation,
            priority: true,
        });
        let first = latest.read().expect("snapshot lock");
        assert_eq!(first.results[0].item_id().key_utf8(), Some("z"));
        assert!(matches!(first.coverage, Coverage::Partial { .. }));
        assert_eq!(
            first.versions.candidate_index(),
            coordinator.index.as_ref().expect("index").generation()
        );
    }

    #[test]
    fn indexed_final_results_match_oracle_after_updates_and_long_gaps() {
        fn summary(snapshot: &Snapshot) -> Vec<(String, Score)> {
            snapshot
                .results()
                .iter()
                .map(|result| {
                    (
                        result.item_id().key_utf8().expect("UTF-8 key").to_owned(),
                        result.score(),
                    )
                })
                .collect()
        }

        let config = EngineConfig {
            worker_count: NonZeroUsize::MIN,
            snapshot_batch: NonZeroUsize::new(8).expect("non-zero"),
            ..EngineConfig::default()
        };
        let expander = StaticExpander::new().with(
            "syokakinaika",
            "消化器内科",
            InterpretationKind::DictionaryExact,
        );
        let oracle = Engine::new(config.clone(), expander.clone()).expect("oracle");
        let indexed = Engine::new_indexed(config, expander).expect("indexed");
        let oracle_source = oracle.create_source("files").expect("oracle source");
        let indexed_source = indexed.create_source("files").expect("indexed source");
        let initial = Batch::new()
            .upsert(Item::new("literal").field("stem", "syokakinaika"))
            .upsert(Item::new("japanese").field("stem", "消化器内科"))
            .upsert(Item::new("gap").field(
                "stem",
                "s_____y_____o_____k_____a_____k_____i_____n_____a_____i_____k_____a",
            ))
            .upsert(Item::new("misc").field("stem", "different"));
        oracle_source
            .apply_batch(initial.clone())
            .expect("oracle batch");
        indexed_source.apply_batch(initial).expect("indexed batch");

        for query in ["syokakinaika", "snk", "different"] {
            let oracle_revision = oracle.set_query(query).expect("oracle query");
            let indexed_revision = indexed.set_query(query).expect("indexed query");
            let oracle_snapshot = wait_complete(&oracle, oracle_revision);
            let indexed_snapshot = wait_complete(&indexed, indexed_revision);
            assert_eq!(
                summary(&indexed_snapshot),
                summary(&oracle_snapshot),
                "query {query}"
            );
            assert_eq!(
                indexed_snapshot.versions().corpus(),
                indexed_snapshot.store_revision()
            );
            assert!(indexed_snapshot.versions().candidate_index() > 0);
            assert_eq!(oracle_snapshot.versions().candidate_index(), 0);
        }

        let before_generation = indexed
            .latest_snapshot()
            .expect("snapshot")
            .versions()
            .candidate_index();
        oracle_source
            .upsert(Item::new("japanese").field("stem", "変更後"))
            .expect("oracle update");
        indexed_source
            .upsert(Item::new("japanese").field("stem", "変更後"))
            .expect("indexed update");
        oracle_source.remove("literal").expect("oracle delete");
        indexed_source.remove("literal").expect("indexed delete");
        let oracle_revision = oracle.set_query("syokakinaika").expect("oracle query");
        let indexed_revision = indexed.set_query("syokakinaika").expect("indexed query");
        let oracle_snapshot = wait_complete(&oracle, oracle_revision);
        let indexed_snapshot = wait_complete(&indexed, indexed_revision);
        assert_eq!(summary(&indexed_snapshot), summary(&oracle_snapshot));
        assert!(indexed_snapshot.versions().candidate_index() > before_generation);

        let before_replace = indexed_snapshot.versions().candidate_index();
        let oracle_replacement = oracle_source
            .begin_replace(ReplaceMode::Atomic)
            .expect("oracle replacement");
        let indexed_replacement = indexed_source
            .begin_replace(ReplaceMode::Atomic)
            .expect("indexed replacement");
        oracle_replacement
            .upsert(Item::new("fresh").field("stem", "新しい候補"))
            .expect("oracle staged upsert");
        indexed_replacement
            .upsert(Item::new("fresh").field("stem", "新しい候補"))
            .expect("indexed staged upsert");
        assert_eq!(
            indexed
                .latest_snapshot()
                .expect("staging snapshot")
                .versions()
                .candidate_index(),
            before_replace
        );
        oracle_replacement.commit().expect("oracle commit");
        indexed_replacement.commit().expect("indexed commit");
        let oracle_revision = oracle.set_query("新しい候補").expect("oracle query");
        let indexed_revision = indexed.set_query("新しい候補").expect("indexed query");
        let oracle_snapshot = wait_complete(&oracle, oracle_revision);
        let indexed_snapshot = wait_complete(&indexed, indexed_revision);
        assert_eq!(summary(&indexed_snapshot), summary(&oracle_snapshot));
        assert_eq!(indexed_snapshot.results().len(), 1);
        assert!(indexed_snapshot.versions().candidate_index() > before_replace);

        oracle.shutdown().expect("oracle shutdown");
        indexed.shutdown().expect("indexed shutdown");
    }
}
