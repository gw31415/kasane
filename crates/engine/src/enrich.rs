//! Candidate-side representation work runs independently of search and source discovery.
//!
//! The original item is registered before a provider is called. Provider output is
//! installed only when the original item's revision, source epoch, and provider
//! generation still match. A stale job therefore cannot bring a deleted or
//! replaced candidate back into the search index.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, SendTimeoutError, Sender, TrySendError, bounded};
use thiserror::Error;

use crate::model::{ApplyAck, Item, ItemId, ItemRevision, ProducerEpoch, RepresentationState};
use crate::representation::{
    CandidateText, ProviderIdentity, RepresentationError, RepresentationLimits,
    RepresentationProvider,
};
use crate::runtime::{EngineError, Source};

/// Provider jobs wait in a bounded queue separate from engine writer and search work.
pub const ENRICHMENT_QUEUE_CAPACITY: usize = 1_024;

const MAX_REPRESENTATIONS_PER_ITEM: usize = 8;
const ADMISSION_FAILURE_DETAIL: &str =
    "representation queue rejected at least one item; completeness cannot be verified";
const CANCELLED_DETAIL: &str = "representation jobs were cancelled before completion";
const ADMISSION_WAIT_SLICE: Duration = Duration::from_millis(10);

#[derive(Debug, Error)]
pub enum EnrichmentError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("representation queue is full ({ENRICHMENT_QUEUE_CAPACITY} jobs)")]
    QueueFull,
    #[error("representation queue is closed")]
    Closed,
    #[error("representation queue admission was cancelled")]
    Cancelled,
    #[error("enrichment ticket item ID does not match its original item or source")]
    WrongItemId,
    #[error("enrichment worker failed: {0}")]
    Worker(String),
}

/// Confirmation that the original candidate was registered and queued for readings.
#[derive(Debug, Clone)]
pub struct EnrichmentReceipt {
    pub original_ack: ApplyAck,
    pub item_id: ItemId,
    pub item_revision: ItemRevision,
    pub producer_epoch: ProducerEpoch,
    pub enqueue_status: EnqueueStatus,
}

/// Queue admission following a successful original-candidate upsert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueStatus {
    Queued,
    QueueFull,
    Closed,
}

#[derive(Debug)]
struct Job {
    item: Item,
    id: ItemId,
    revision: ItemRevision,
    epoch: ProducerEpoch,
}

enum Message {
    Enrich(Job),
    Barrier(Sender<()>),
}

struct WorkerState {
    pending: Arc<AtomicUsize>,
    admission_failed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    state_gate: Arc<Mutex<()>>,
}

/// A single provider worker with a bounded, dedicated queue.
///
/// `publish_original` commits the unmodified candidate through the normal
/// source writer before enqueuing a provider job. If the enrichment queue is
/// full, that original registration remains committed; callers may retry with
/// [`Self::enqueue_registered`] using the revision they already hold.
pub struct EnrichmentQueue {
    source: Source,
    provider: ProviderIdentity,
    pending: Arc<AtomicUsize>,
    admission_failed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    /// Serializes queue admission with worker completion state publication.
    state_gate: Arc<Mutex<()>>,
    sender: Mutex<Option<Sender<Message>>>,
    worker: Mutex<Option<JoinHandle<RepresentationState>>>,
}

impl std::fmt::Debug for EnrichmentQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrichmentQueue")
            .field("source", &self.source.id())
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl EnrichmentQueue {
    /// Starts one worker for this provider identity and source.
    ///
    /// Start a new queue when provider rules or dictionary generation changes.
    /// The source's conditional update APIs discard output from any previous
    /// queue still finishing work.
    pub fn new<P>(source: Source, provider: P) -> Result<Self, EnrichmentError>
    where
        P: RepresentationProvider,
    {
        let identity = provider.identity().clone();
        let generation = identity.generation();
        // An empty queue has finished all currently known representation work.
        source.set_representation_provider(&identity, RepresentationState::Ready { generation })?;
        let (sender, receiver) = bounded(ENRICHMENT_QUEUE_CAPACITY);
        let worker_source = source.clone();
        let worker_identity = identity.clone();
        let pending = Arc::new(AtomicUsize::new(0));
        let admission_failed = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let state_gate = Arc::new(Mutex::new(()));
        let worker_state = WorkerState {
            pending: Arc::clone(&pending),
            admission_failed: Arc::clone(&admission_failed),
            cancelled: Arc::clone(&cancelled),
            state_gate: Arc::clone(&state_gate),
        };
        let provider: Arc<dyn RepresentationProvider> = Arc::new(provider);
        let worker = thread::Builder::new()
            .name("kasane-representation-provider".to_owned())
            .spawn(move || {
                work_loop(
                    receiver,
                    worker_source,
                    provider,
                    worker_identity,
                    worker_state,
                )
            })
            .map_err(|error| {
                let _ = source.set_representation_state_if_provider(
                    source.producer().epoch(),
                    &identity,
                    RepresentationState::Failed {
                        generation,
                        detail: error.to_string(),
                    },
                );
                EnrichmentError::Worker(error.to_string())
            })?;
        Ok(Self {
            source,
            provider: identity,
            pending,
            admission_failed,
            cancelled,
            state_gate,
            sender: Mutex::new(Some(sender)),
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Register an item's original fields now, then schedule derived readings.
    ///
    /// The receipt always retains the registered revision even when the
    /// bounded provider queue is full or closed. The caller still owns the
    /// input item and may retry `enqueue_registered` with the receipt's ticket.
    pub fn publish_original(&self, item: &Item) -> Result<EnrichmentReceipt, EnrichmentError> {
        let epoch = self.source.producer().epoch();
        let id = ItemId::new(self.source.id().clone(), item.key().to_os_string());
        let (ack, revision) = self.source.upsert_with_item_revision(item.clone())?;
        let enqueue_status = match self.enqueue_registered(item, id.clone(), revision, epoch) {
            Ok(()) => EnqueueStatus::Queued,
            Err(EnrichmentError::QueueFull) => EnqueueStatus::QueueFull,
            Err(EnrichmentError::Closed) => EnqueueStatus::Closed,
            Err(error) => return Err(error),
        };
        Ok(EnrichmentReceipt {
            original_ack: ack,
            item_id: id,
            item_revision: revision,
            producer_epoch: epoch,
            enqueue_status,
        })
    }

    /// Schedule a previously registered original item without touching source data.
    ///
    /// The ticket must contain the revision and epoch returned or used by its
    /// original upsert. The worker never unconditionally upserts an item.
    pub fn enqueue_registered(
        &self,
        item: &Item,
        id: ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
    ) -> Result<(), EnrichmentError> {
        if id.source() != self.source.id() || id.key() != item.key() {
            return Err(EnrichmentError::WrongItemId);
        }
        let guard = self
            .sender
            .lock()
            .map_err(|_| EnrichmentError::Worker("queue lock is poisoned".to_owned()))?;
        let Some(sender) = guard.as_ref() else {
            let _state_guard = self
                .state_gate
                .lock()
                .map_err(|_| EnrichmentError::Worker("queue state lock is poisoned".to_owned()))?;
            self.mark_admission_failed_locked(epoch);
            return Err(EnrichmentError::Closed);
        };
        let _state_guard = self
            .state_gate
            .lock()
            .map_err(|_| EnrichmentError::Worker("queue state lock is poisoned".to_owned()))?;
        let pending = self.pending.fetch_add(1, Ordering::AcqRel) + 1;
        // The worker cannot finish this job before it is sent, and the pending
        // count cannot reach zero while this admission is being decided.
        // Publish Building now so snapshots do not claim that all known
        // readings are ready during the queued-but-not-dequeued interval.
        let _ = self.source.set_representation_state_if_provider(
            epoch,
            &self.provider,
            pending_state(
                self.provider.generation(),
                0,
                pending,
                &self.admission_failed,
            ),
        );
        match sender.try_send(Message::Enrich(Job {
            item: item.clone(),
            id,
            revision,
            epoch,
        })) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.mark_admission_failed_locked(epoch);
                self.pending.fetch_sub(1, Ordering::AcqRel);
                Err(EnrichmentError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.mark_admission_failed_locked(epoch);
                self.pending.fetch_sub(1, Ordering::AcqRel);
                Err(EnrichmentError::Closed)
            }
        }
    }

    /// Admit a registered item without dropping its reading job when the bounded
    /// queue is temporarily full. Call from a discovery worker, never an input
    /// or search thread. Original fields are already searchable while this waits.
    pub fn enqueue_registered_blocking(
        &self,
        item: &Item,
        id: ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
    ) -> Result<(), EnrichmentError> {
        self.enqueue_registered_blocking_owned(item.clone(), id, revision, epoch)
    }

    /// Admit an already registered original using an owned item. The caller
    /// can rebuild the item from a compact ticket without cloning it again
    /// before the bounded provider queue takes ownership.
    pub fn enqueue_registered_blocking_owned(
        &self,
        item: Item,
        id: ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
    ) -> Result<(), EnrichmentError> {
        self.enqueue_registered_interruptible_owned(item, id, revision, epoch, || false)
    }

    /// Admit an owned ticket while periodically checking whether its caller
    /// has stopped. Queued jobs already accepted are handled by
    /// [`Self::cancel_shutdown`] when a CLI session exits.
    pub fn enqueue_registered_interruptible_owned(
        &self,
        item: Item,
        id: ItemId,
        revision: ItemRevision,
        epoch: ProducerEpoch,
        mut should_stop: impl FnMut() -> bool,
    ) -> Result<(), EnrichmentError> {
        if id.source() != self.source.id() || id.key() != item.key() {
            return Err(EnrichmentError::WrongItemId);
        }
        if should_stop() || self.cancelled.load(Ordering::Acquire) {
            return Err(EnrichmentError::Cancelled);
        }
        let guard = self
            .sender
            .lock()
            .map_err(|_| EnrichmentError::Worker("queue lock is poisoned".to_owned()))?;
        let Some(sender) = guard.as_ref() else {
            let _state_guard = self
                .state_gate
                .lock()
                .map_err(|_| EnrichmentError::Worker("queue state lock is poisoned".to_owned()))?;
            self.mark_admission_failed_locked(epoch);
            return Err(EnrichmentError::Closed);
        };
        let state_guard = self
            .state_gate
            .lock()
            .map_err(|_| EnrichmentError::Worker("queue state lock is poisoned".to_owned()))?;
        let pending = self.pending.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.source.set_representation_state_if_provider(
            epoch,
            &self.provider,
            pending_state(
                self.provider.generation(),
                0,
                pending,
                &self.admission_failed,
            ),
        );
        // Other jobs may finish while this send waits for capacity. The pending
        // count keeps the source in Building until this job is processed.
        drop(state_guard);
        let mut message = Message::Enrich(Job {
            item,
            id,
            revision,
            epoch,
        });
        loop {
            if should_stop() || self.cancelled.load(Ordering::Acquire) {
                self.cancelled.store(true, Ordering::Release);
                let _state_guard = self.state_gate.lock().map_err(|_| {
                    EnrichmentError::Worker("queue state lock is poisoned".to_owned())
                })?;
                let remaining = self
                    .pending
                    .fetch_sub(1, Ordering::AcqRel)
                    .saturating_sub(1);
                let _ = self.source.set_representation_state_if_provider(
                    epoch,
                    &self.provider,
                    if remaining == 0 {
                        RepresentationState::Failed {
                            generation: self.provider.generation(),
                            detail: CANCELLED_DETAIL.to_owned(),
                        }
                    } else {
                        pending_state(
                            self.provider.generation(),
                            0,
                            remaining,
                            &self.admission_failed,
                        )
                    },
                );
                return Err(EnrichmentError::Cancelled);
            }
            match sender.send_timeout(message, ADMISSION_WAIT_SLICE) {
                Ok(()) => return Ok(()),
                Err(SendTimeoutError::Timeout(returned)) => message = returned,
                Err(SendTimeoutError::Disconnected(_)) => {
                    let _state_guard = self.state_gate.lock().map_err(|_| {
                        EnrichmentError::Worker("queue state lock is poisoned".to_owned())
                    })?;
                    self.mark_admission_failed_locked(epoch);
                    self.pending.fetch_sub(1, Ordering::AcqRel);
                    return Err(EnrichmentError::Closed);
                }
            }
        }
    }

    /// Wait until jobs already enqueued by this caller have been processed.
    /// Concurrent producers may submit more jobs after the barrier.
    pub fn flush(&self, timeout: Duration) -> Result<bool, EnrichmentError> {
        let (barrier_tx, barrier_rx) = bounded(1);
        {
            let guard = self
                .sender
                .lock()
                .map_err(|_| EnrichmentError::Worker("queue lock is poisoned".to_owned()))?;
            let Some(sender) = guard.as_ref() else {
                return Err(EnrichmentError::Closed);
            };
            match sender.send_timeout(Message::Barrier(barrier_tx), timeout) {
                Ok(()) => {}
                Err(SendTimeoutError::Timeout(_)) => return Ok(false),
                Err(SendTimeoutError::Disconnected(_)) => return Err(EnrichmentError::Closed),
            }
        }
        match barrier_rx.recv_timeout(timeout) {
            Ok(()) => Ok(true),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(false),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(EnrichmentError::Closed),
        }
    }

    /// Close the queue and join its dedicated worker. Call before engine shutdown.
    pub fn shutdown(self) -> Result<(), EnrichmentError> {
        self.shutdown_report().map(|_| ())
    }

    /// Return the final reading state after every admitted job has finished.
    /// A provider failure is reported as `RepresentationState::Failed` while
    /// original fields remain available in the source.
    pub fn shutdown_report(self) -> Result<RepresentationState, EnrichmentError> {
        self.close_sender()?;
        let worker = self
            .worker
            .lock()
            .map_err(|_| EnrichmentError::Worker("worker lock is poisoned".to_owned()))?
            .take();
        if let Some(worker) = worker {
            return worker
                .join()
                .map_err(|_| EnrichmentError::Worker("representation worker panicked".to_owned()));
        }
        Err(EnrichmentError::Worker(
            "representation worker was missing".to_owned(),
        ))
    }

    /// Stop future provider analysis for jobs not yet started, then close and
    /// join the queue. A provider call already in progress must return before
    /// this join can finish.
    pub fn cancel_shutdown(self) -> Result<(), EnrichmentError> {
        self.cancelled.store(true, Ordering::Release);
        self.shutdown()
    }

    fn close_sender(&self) -> Result<(), EnrichmentError> {
        self.sender
            .lock()
            .map_err(|_| EnrichmentError::Worker("queue lock is poisoned".to_owned()))?
            .take();
        Ok(())
    }

    fn mark_admission_failed_locked(&self, epoch: ProducerEpoch) {
        // A rejected receipt can be retried, but this queue has no ledger that
        // proves every rejected receipt was later recovered. Keep the source
        // state conservative for this provider generation.
        self.admission_failed.store(true, Ordering::Release);
        let _ = self.source.set_representation_state_if_provider(
            epoch,
            &self.provider,
            RepresentationState::Failed {
                generation: self.provider.generation(),
                detail: ADMISSION_FAILURE_DETAIL.to_owned(),
            },
        );
    }
}

impl Drop for EnrichmentQueue {
    fn drop(&mut self) {
        // A slow provider must not block a discovery or UI thread's Drop.
        if let Ok(mut sender) = self.sender.lock() {
            sender.take();
        }
    }
}

fn work_loop(
    receiver: Receiver<Message>,
    source: Source,
    provider: Arc<dyn RepresentationProvider>,
    identity: ProviderIdentity,
    worker_state: WorkerState,
) -> RepresentationState {
    let WorkerState {
        pending,
        admission_failed,
        cancelled,
        state_gate,
    } = worker_state;
    let generation = identity.generation();
    let mut state_epoch = source.producer().epoch();
    let mut completed = 0_usize;
    let mut first_error: Option<String> = None;
    while let Ok(message) = receiver.recv() {
        match message {
            Message::Barrier(reply) => {
                let _ = reply.try_send(());
            }
            Message::Enrich(job) => {
                state_epoch = job.epoch;
                if cancelled.load(Ordering::Acquire) {
                    // The queue is closing. No result from these jobs will be
                    // published, so account for them without a writer request
                    // per skipped item. The final Failed state is published
                    // once after the receiver is drained.
                    completed = completed.saturating_add(1);
                    pending.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                {
                    let _guard = state_gate.lock().unwrap_or_else(|error| error.into_inner());
                    let _ = source.set_representation_state_if_provider(
                        job.epoch,
                        &identity,
                        pending_state(
                            generation,
                            completed,
                            pending.load(Ordering::Acquire),
                            &admission_failed,
                        ),
                    );
                }
                let result = if cancelled.load(Ordering::Acquire) {
                    Ok(Ok(false))
                } else {
                    catch_unwind(AssertUnwindSafe(|| {
                        process_job(&source, provider.as_ref(), &identity, job, &cancelled)
                    }))
                };
                match result {
                    Ok(Ok(_accepted)) => {}
                    Ok(Err(error)) => {
                        first_error.get_or_insert_with(|| error.to_string());
                    }
                    Err(_) => {
                        first_error.get_or_insert_with(|| "provider panicked".to_owned());
                    }
                }
                completed = completed.saturating_add(1);
                let _guard = state_gate.lock().unwrap_or_else(|error| error.into_inner());
                let remaining = pending.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
                let state = if remaining == 0 {
                    final_state(generation, &first_error, &admission_failed, &cancelled)
                } else {
                    pending_state(generation, completed, remaining, &admission_failed)
                };
                let _ = source.set_representation_state_if_provider(state_epoch, &identity, state);
            }
        }
    }
    let _guard = state_gate.lock().unwrap_or_else(|error| error.into_inner());
    let state = final_state(generation, &first_error, &admission_failed, &cancelled);
    let _ = source.set_representation_state_if_provider(state_epoch, &identity, state.clone());
    state
}

fn final_state(
    generation: u64,
    first_error: &Option<String>,
    admission_failed: &AtomicBool,
    cancelled: &AtomicBool,
) -> RepresentationState {
    if let Some(detail) = first_error {
        return RepresentationState::Failed {
            generation,
            detail: detail.clone(),
        };
    }
    if admission_failed.load(Ordering::Acquire) {
        return RepresentationState::Failed {
            generation,
            detail: ADMISSION_FAILURE_DETAIL.to_owned(),
        };
    }
    if cancelled.load(Ordering::Acquire) {
        return RepresentationState::Failed {
            generation,
            detail: CANCELLED_DETAIL.to_owned(),
        };
    }
    RepresentationState::Ready { generation }
}

fn pending_state(
    generation: u64,
    completed: usize,
    pending: usize,
    admission_failed: &AtomicBool,
) -> RepresentationState {
    if admission_failed.load(Ordering::Acquire) {
        return RepresentationState::Failed {
            generation,
            detail: ADMISSION_FAILURE_DETAIL.to_owned(),
        };
    }
    RepresentationState::Building {
        generation,
        completed,
        pending,
    }
}

fn process_job(
    source: &Source,
    provider: &dyn RepresentationProvider,
    identity: &ProviderIdentity,
    job: Job,
    cancelled: &AtomicBool,
) -> Result<bool, WorkError> {
    let mut output = Vec::new();
    let remaining = MAX_REPRESENTATIONS_PER_ITEM.saturating_sub(job.item.representations().len());
    for field in job.item.fields() {
        for (value_index, text) in field.values().iter().enumerate() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            let candidate = CandidateText::for_item(&job.id, field.id(), value_index, text);
            let representations = provider.representations(candidate)?;
            if representations.len() > remaining.saturating_sub(output.len()) {
                return Err(WorkError::TooManyRepresentations);
            }
            for representation in representations {
                if representation.provider() != identity {
                    return Err(WorkError::WrongProvider);
                }
                representation.validate(candidate, RepresentationLimits::default())?;
                output.push(representation);
            }
        }
    }
    if output.is_empty() {
        return Ok(false);
    }
    if cancelled.load(Ordering::Acquire) {
        return Ok(false);
    }
    source
        .upsert_representations_if_current(&job.id, job.revision, job.epoch, identity, output)
        .map_err(WorkError::Engine)
}

#[derive(Debug, Error)]
enum WorkError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Representation(#[from] RepresentationError),
    #[error("provider returned more than eight representations for one item")]
    TooManyRepresentations,
    #[error("provider returned a representation from another provider generation")]
    WrongProvider,
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::japanese::LiteralOnly;
    use crate::model::{EngineConfig, ReplaceMode, SourceState};
    use crate::representation::{Confidence, OriginSpan, RepresentationInput, RepresentationKind};
    use crate::runtime::Engine;

    #[derive(Default)]
    struct GateState {
        started: bool,
        released: bool,
    }

    #[derive(Clone)]
    struct Gate(Arc<(Mutex<GateState>, Condvar)>, Duration);

    impl Default for Gate {
        fn default() -> Self {
            Self(Arc::default(), Duration::from_secs(3))
        }
    }

    impl Gate {
        fn with_block_timeout(timeout: Duration) -> Self {
            Self(Arc::default(), timeout)
        }

        fn wait_started(&self) {
            let (lock, signal) = &*self.0;
            let guard = lock.lock().expect("gate lock");
            let (guard, _) = signal
                .wait_timeout_while(guard, Duration::from_secs(3), |state| !state.started)
                .expect("gate wait");
            assert!(guard.started, "provider did not start");
        }

        fn release(&self) {
            let (lock, signal) = &*self.0;
            let mut guard = lock.lock().expect("gate lock");
            guard.released = true;
            signal.notify_all();
        }

        fn block_provider(&self) -> Result<(), RepresentationError> {
            let (lock, signal) = &*self.0;
            let mut guard = lock.lock().expect("gate lock");
            guard.started = true;
            signal.notify_all();
            let (guard_after, _) = signal
                .wait_timeout_while(guard, self.1, |state| !state.released)
                .expect("gate wait");
            guard = guard_after;
            if guard.released {
                Ok(())
            } else {
                Err(RepresentationError::ProviderFailure {
                    provider: "fixture".to_owned(),
                    message: "timed out waiting for fixture release".to_owned(),
                })
            }
        }
    }

    struct ReadingProvider {
        identity: ProviderIdentity,
        gate: Option<Gate>,
        readings: Vec<&'static str>,
    }

    impl ReadingProvider {
        fn new(generation: u64, gate: Option<Gate>, readings: Vec<&'static str>) -> Self {
            Self {
                identity: ProviderIdentity::new("fixture", "1", generation).expect("identity"),
                gate,
                readings,
            }
        }
    }

    impl RepresentationProvider for ReadingProvider {
        fn identity(&self) -> &ProviderIdentity {
            &self.identity
        }

        fn representations(
            &self,
            candidate: CandidateText<'_>,
        ) -> Result<Vec<RepresentationInput>, RepresentationError> {
            if let Some(gate) = &self.gate {
                gate.block_provider()?;
            }
            Ok(self
                .readings
                .iter()
                .map(|reading| {
                    RepresentationInput::new(
                        RepresentationKind::ReadingRomaji,
                        *reading,
                        vec![OriginSpan::new(
                            candidate.field_id().clone(),
                            candidate.value_index(),
                            0..candidate.text().len(),
                            0..reading.len(),
                        )],
                        self.identity.clone(),
                        Confidence::CERTAIN,
                        4,
                    )
                })
                .collect())
        }
    }

    fn setup() -> (Engine, Source) {
        let engine = Engine::new(EngineConfig::default(), LiteralOnly).expect("engine");
        let source = engine.create_source("files").expect("source");
        source.set_state(SourceState::Ready).expect("source state");
        (engine, source)
    }

    fn candidate() -> Item {
        Item::new("digestive")
            .field("stem", "消化器内科")
            .field("path", "Documents/消化器内科.txt")
    }

    fn wait_until(engine: &Engine, condition: impl Fn(&crate::model::Snapshot) -> bool) {
        let subscription = engine.subscribe().expect("subscribe");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snapshot = engine.latest_snapshot().expect("snapshot");
            if condition(&snapshot) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "snapshot did not reach expected state"
            );
            subscription
                .recv_timeout(Duration::from_millis(50))
                .expect("subscription");
        }
    }

    #[test]
    fn original_is_visible_while_slow_reading_provider_is_blocked() {
        let (engine, source) = setup();
        engine.set_query("消化器").expect("query");
        let gate = Gate::default();
        let queue = EnrichmentQueue::new(
            source,
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        gate.wait_started();
        wait_until(&engine, |snapshot| {
            snapshot.results().iter().any(|result| {
                result.item_id() == &receipt.item_id
                    && result.item_revision() == receipt.item_revision
            }) && snapshot.representation_states().iter().any(|(_, state)| {
                *state
                    == RepresentationState::Building {
                        generation: 7,
                        completed: 0,
                        pending: 1,
                    }
            })
        });
        let queued = queue
            .publish_original(&Item::new("second").field("stem", "内科"))
            .expect("second original");
        assert_eq!(queued.enqueue_status, EnqueueStatus::Queued);
        wait_until(&engine, |snapshot| {
            snapshot.representation_states().iter().any(|(_, state)| {
                *state
                    == RepresentationState::Building {
                        generation: 7,
                        completed: 0,
                        pending: 2,
                    }
            })
        });
        gate.release();
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        engine.set_query("shoukakinaika").expect("romaji query");
        wait_until(&engine, |snapshot| {
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id() == &receipt.item_id)
        });
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn stale_revision_and_deleted_candidate_do_not_reappear() {
        let (engine, source) = setup();
        engine.set_query("shoukakinaika").expect("query");
        let gate = Gate::default();
        let queue = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        let original = candidate();
        let receipt = queue.publish_original(&original).expect("original");
        gate.wait_started();
        source
            .upsert(Item::new("digestive").field("stem", "別の診療科"))
            .expect("replace candidate revision");
        gate.release();
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| {
            snapshot.known_items() == 1 && snapshot.coverage() == crate::model::Coverage::Complete
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("snapshot")
                .results()
                .is_empty()
        );
        assert!(
            !engine
                .validate_item(&receipt.item_id, receipt.item_revision)
                .expect("validate old revision")
        );

        // A second delayed job is discarded after a deletion as well.
        let gate = Gate::default();
        let second = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(8, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("second queue");
        second.publish_original(&original).expect("original again");
        gate.wait_started();
        source
            .remove(original.key().to_os_string())
            .expect("delete");
        gate.release();
        assert!(second.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| {
            snapshot.known_items() == 0 && snapshot.coverage() == crate::model::Coverage::Complete
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("snapshot")
                .results()
                .is_empty()
        );
        second.shutdown().expect("second queue shutdown");
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn advancing_epoch_invalidates_readings_but_keeps_original() {
        let (engine, source) = setup();
        let provider = ProviderIdentity::new("fixture", "1", 7).expect("provider");
        source
            .set_representation_provider(&provider, RepresentationState::Ready { generation: 7 })
            .expect("register provider");
        let original = candidate();
        let reading = "shoukakinaika";
        source
            .upsert(original.representation(RepresentationInput::new(
                RepresentationKind::ReadingRomaji,
                reading,
                vec![OriginSpan::new(
                    crate::model::FieldId::new("stem"),
                    0,
                    0.."消化器内科".len(),
                    0..reading.len(),
                )],
                provider,
                Confidence::CERTAIN,
                4,
            )))
            .expect("reading candidate");
        engine.set_query(reading).expect("reading query");
        wait_until(&engine, |snapshot| {
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == "digestive")
                && snapshot.coverage() == crate::model::Coverage::Complete
        });

        source.advance_epoch().expect("new epoch");
        wait_until(&engine, |snapshot| {
            snapshot.known_items() == 1
                && snapshot.results().is_empty()
                && snapshot.coverage() == crate::model::Coverage::Complete
                && snapshot
                    .representation_states()
                    .iter()
                    .any(|(_, state)| *state == RepresentationState::Disabled)
        });
        engine.set_query("消化器内科").expect("original query");
        wait_until(&engine, |snapshot| {
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id().key() == "digestive")
        });
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn failed_queue_admission_is_not_reported_as_ready() {
        let (engine, source) = setup();
        let queue =
            EnrichmentQueue::new(source, ReadingProvider::new(7, None, vec![])).expect("queue");
        queue.close_sender().expect("close sender");
        let receipt = queue.publish_original(&candidate()).expect("original");
        assert_eq!(receipt.enqueue_status, EnqueueStatus::Closed);
        wait_until(&engine, |snapshot| {
            snapshot.known_items() == 1
                && snapshot.representation_states().iter().any(|(_, state)| {
                    matches!(
                        state,
                        RepresentationState::Failed { generation: 7, detail }
                            if detail == ADMISSION_FAILURE_DETAIL
                    )
                })
        });
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn old_generation_and_replacement_epoch_reject_late_output() {
        let (engine, source) = setup();
        engine.set_query("shoukakinaika").expect("query");
        let gate = Gate::default();
        let queue = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        queue.publish_original(&candidate()).expect("original");
        gate.wait_started();
        let next_provider = ProviderIdentity::new("fixture", "1", 8).expect("next provider");
        source
            .set_representation_provider(
                &next_provider,
                RepresentationState::Building {
                    generation: 8,
                    completed: 0,
                    pending: 0,
                },
            )
            .expect("provider generation change");
        let replacement = source.begin_replace(ReplaceMode::Live).expect("replace");
        replacement
            .upsert(Item::new("other").field("stem", "別の診療科"))
            .expect("replace upsert");
        replacement.commit().expect("replace commit");
        gate.release();
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| {
            snapshot.known_items() == 1 && snapshot.coverage() == crate::model::Coverage::Complete
        });
        assert!(
            engine
                .latest_snapshot()
                .expect("snapshot")
                .results()
                .is_empty()
        );
        let snapshot = engine.latest_snapshot().expect("snapshot");
        let state = &snapshot.representation_states()[0].1;
        assert_ne!(*state, RepresentationState::Ready { generation: 7 });
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn provider_generation_change_alone_rejects_output_and_old_state() {
        let (engine, source) = setup();
        engine.set_query("shoukakinaika").expect("query");
        let gate = Gate::default();
        let queue = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        gate.wait_started();
        let next_provider = ProviderIdentity::new("fixture", "1", 8).expect("next provider");
        source
            .set_representation_provider(
                &next_provider,
                RepresentationState::Ready { generation: 8 },
            )
            .expect("provider generation change");
        gate.release();
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        assert!(
            engine
                .validate_item(&receipt.item_id, receipt.item_revision)
                .expect("validate unchanged item")
        );
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert_eq!(
            snapshot.representation_states()[0].1,
            RepresentationState::Ready { generation: 8 }
        );
        assert!(snapshot.results().is_empty());
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn same_generation_different_provider_identity_rejects_old_output() {
        let (engine, source) = setup();
        engine.set_query("shoukakinaika").expect("query");
        let gate = Gate::default();
        let queue = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        gate.wait_started();
        let other_provider = ProviderIdentity::new("different", "2", 7).expect("other provider");
        source
            .set_representation_provider(
                &other_provider,
                RepresentationState::Ready { generation: 7 },
            )
            .expect("switch identity at same generation");
        gate.release();
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        assert!(
            engine
                .validate_item(&receipt.item_id, receipt.item_revision)
                .expect("validate unchanged item")
        );
        assert!(
            engine
                .latest_snapshot()
                .expect("snapshot")
                .results()
                .is_empty()
        );
        assert!(
            !source
                .set_representation_state_if_provider(
                    receipt.producer_epoch,
                    &queue.provider,
                    RepresentationState::Ready { generation: 7 },
                )
                .expect("old state CAS")
        );
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn switching_provider_hides_previously_registered_old_reading() {
        let (engine, source) = setup();
        engine.set_query("shoukakinaika").expect("query");
        let queue = EnrichmentQueue::new(
            source.clone(),
            ReadingProvider::new(7, None, vec!["shoukakinaika"]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| {
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id() == &receipt.item_id)
        });

        let newer = ProviderIdentity::new("different", "2", 7).expect("new provider");
        source
            .set_representation_provider(&newer, RepresentationState::Ready { generation: 7 })
            .expect("switch provider");
        engine
            .set_query("shoukakinaika")
            .expect("requery after provider switch");
        wait_until(&engine, |snapshot| {
            snapshot.coverage() == crate::model::Coverage::Complete && snapshot.results().is_empty()
        });
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn first_provider_registration_does_not_mix_an_existing_manual_reading() {
        let (engine, source) = setup();
        let old = ProviderIdentity::new("manual", "1", 1).expect("manual identity");
        let stem = "消化器内科";
        source
            .apply_batch(
                crate::model::Batch::new().upsert(candidate().representation(
                    RepresentationInput::new(
                        RepresentationKind::ReadingRomaji,
                        "shoukakinaika",
                        vec![OriginSpan::new(
                            crate::model::FieldId::new("stem"),
                            0,
                            0..stem.len(),
                            0.."shoukakinaika".len(),
                        )],
                        old,
                        Confidence::CERTAIN,
                        4,
                    ),
                )),
            )
            .expect("manual reading");
        engine.set_query("shoukakinaika").expect("manual query");
        wait_until(&engine, |snapshot| snapshot.results().len() == 1);

        let newer = ProviderIdentity::new("parser", "1", 2).expect("new provider");
        source
            .set_representation_provider(&newer, RepresentationState::Ready { generation: 2 })
            .expect("first provider");
        engine.set_query("shoukakinaika").expect("requery");
        wait_until(&engine, |snapshot| {
            snapshot.coverage() == crate::model::Coverage::Complete && snapshot.results().is_empty()
        });
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn multiple_readings_share_one_candidate_identity() {
        let (engine, source) = setup();
        engine.set_query("syoukakinaika").expect("query");
        let queue = EnrichmentQueue::new(
            source,
            ReadingProvider::new(7, None, vec!["shoukakinaika", "syoukakinaika"]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| snapshot.results().len() == 1);
        let snapshot = engine.latest_snapshot().expect("snapshot");
        assert_eq!(snapshot.results()[0].item_id(), &receipt.item_id);
        assert_ne!(snapshot.results()[0].item_revision(), receipt.item_revision);
        assert_eq!(snapshot.known_items(), 1);
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn provider_overflow_fails_enrichment_but_keeps_original_fields() {
        let (engine, source) = setup();
        engine.set_query("消化器").expect("query");
        let queue = EnrichmentQueue::new(
            source,
            ReadingProvider::new(7, None, vec!["shoukakinaika"; 9]),
        )
        .expect("queue");
        let receipt = queue.publish_original(&candidate()).expect("original");
        assert!(queue.flush(Duration::from_secs(3)).expect("flush"));
        wait_until(&engine, |snapshot| {
            snapshot
                .results()
                .iter()
                .any(|result| result.item_id() == &receipt.item_id)
                && snapshot.representation_states().iter().any(|(_, state)| {
                    matches!(state, RepresentationState::Failed { generation: 7, .. })
                })
        });
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }

    #[test]
    fn queue_saturation_keeps_original_revision_ticket_for_retry() {
        let (engine, source) = setup();
        // Admitting 1,024 jobs also publishes per-job state to the engine.
        // Keep this worker blocked until the queue is filled on slow debug
        // builds instead of letting the fixture's usual 3 s timeout drain it.
        let gate = Gate::with_block_timeout(Duration::from_secs(60));
        let queue = EnrichmentQueue::new(
            source,
            ReadingProvider::new(7, Some(gate.clone()), vec!["shoukakinaika"]),
        )
        .expect("queue");
        let item = candidate();
        let first = queue.publish_original(&item).expect("first original");
        gate.wait_started();
        for _ in 0..ENRICHMENT_QUEUE_CAPACITY {
            queue
                .enqueue_registered(
                    &item,
                    first.item_id.clone(),
                    first.item_revision,
                    first.producer_epoch,
                )
                .expect("fill dedicated queue");
        }
        let overflow = Item::new("overflow").field("stem", "消化器内科");
        let receipt = queue
            .publish_original(&overflow)
            .expect("overflow original");
        assert_eq!(receipt.enqueue_status, EnqueueStatus::QueueFull);
        assert!(
            engine
                .validate_item(&receipt.item_id, receipt.item_revision)
                .expect("original is registered")
        );
        wait_until(&engine, |snapshot| {
            snapshot.representation_states().iter().any(|(_, state)| {
                matches!(
                    state,
                    RepresentationState::Failed { generation: 7, detail }
                        if detail == ADMISSION_FAILURE_DETAIL
                )
            })
        });
        gate.release();
        assert!(queue.flush(Duration::from_secs(30)).expect("flush"));
        queue
            .enqueue_registered(
                &overflow,
                receipt.item_id.clone(),
                receipt.item_revision,
                receipt.producer_epoch,
            )
            .expect("retry using receipt");
        assert!(queue.flush(Duration::from_secs(30)).expect("flush retry"));
        queue.shutdown().expect("queue shutdown");
        engine.shutdown().expect("engine shutdown");
    }
}
