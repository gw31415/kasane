//! Optional, local phase tracing for the sample interactive CLI.
//! Records timings and counts only; file names and query contents are omitted.
//! A separately selected target can be followed by ID without writing its name.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kasane_engine::{
    CandidateDiagnostic, CandidateEvaluation, CandidateSurface, CandidateTermOutcome, Coverage,
    InterpretationKind, RepresentationKind, RepresentationState, SourceState, TermMatch,
};

const SCHEMA: &str = "kasane.cli-phase-trace.v2";
const MAX_EVENTS: usize = 100_000;
const MAX_TARGET_EVENTS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Phase {
    Input,
    QuerySubmit,
    QueryReady,
    ResultLimitGrow,
    SnapshotFetch,
    SnapshotPublish,
    SnapshotKnown,
    SnapshotEvaluated,
    SnapshotMatched,
    ReadingPending,
    RepaintQueue,
    RepaintPrint,
    HintRender,
    DiscoveryEnumerate,
    DiscoveryVisit,
    DiscoveryOpenDirectoriesPeak,
    DiscoveryBatchBuild,
    OriginalRegister,
    ReadingTicketSend,
    ReadingTicketBacklogBytes,
    ReadingTicketPeakBytes,
    ReadingTicketValidate,
    ReadingQueueAdmission,
    ReadingProviderInit,
    ReadingQueueStart,
    ReadingAnalysis,
    ReadingPublishWriterWait,
    ReadingTicketAdded,
    ReadingTicketUnknown,
    ReadingTicketStale,
    ReadingTicketIneligible,
    ReadingTicketLimited,
    ReadingTicketRegistrationRejected,
    ReadingTicketProviderFailed,
    ReadingTicketCancelled,
    ReadingTicketRetryPending,
    ReadingTicketUnresolved,
    ReadingTicketInvalidOutcome,
    ReadingTicketLedgerPeakBytes,
    ReadingDrain,
    DiscoveryReady,
}

impl Phase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::QuerySubmit => "query_submit",
            Self::QueryReady => "query_ready",
            Self::ResultLimitGrow => "result_limit_grow",
            Self::SnapshotFetch => "snapshot_fetch",
            Self::SnapshotPublish => "snapshot_publish",
            Self::SnapshotKnown => "snapshot_known",
            Self::SnapshotEvaluated => "snapshot_evaluated",
            Self::SnapshotMatched => "snapshot_matched",
            Self::ReadingPending => "reading_pending",
            Self::RepaintQueue => "repaint_queue",
            Self::RepaintPrint => "repaint_print",
            Self::HintRender => "hint_render",
            Self::DiscoveryEnumerate => "discovery_enumerate",
            Self::DiscoveryVisit => "discovery_visit",
            Self::DiscoveryOpenDirectoriesPeak => "discovery_open_directories_peak",
            Self::DiscoveryBatchBuild => "discovery_batch_build",
            Self::OriginalRegister => "original_register",
            Self::ReadingTicketSend => "reading_ticket_send",
            Self::ReadingTicketBacklogBytes => "reading_ticket_backlog_bytes_lower_bound",
            Self::ReadingTicketPeakBytes => "reading_ticket_peak_bytes_lower_bound",
            Self::ReadingTicketValidate => "reading_ticket_validate",
            Self::ReadingQueueAdmission => "reading_queue_admission",
            Self::ReadingProviderInit => "reading_provider_init",
            Self::ReadingQueueStart => "reading_queue_start",
            Self::ReadingAnalysis => "reading_analysis",
            Self::ReadingPublishWriterWait => "reading_publish_writer_wait",
            Self::ReadingTicketAdded => "reading_ticket_added",
            Self::ReadingTicketUnknown => "reading_ticket_unknown",
            Self::ReadingTicketStale => "reading_ticket_stale",
            Self::ReadingTicketIneligible => "reading_ticket_ineligible",
            Self::ReadingTicketLimited => "reading_ticket_limited",
            Self::ReadingTicketRegistrationRejected => "reading_ticket_registration_rejected",
            Self::ReadingTicketProviderFailed => "reading_ticket_provider_failed",
            Self::ReadingTicketCancelled => "reading_ticket_cancelled",
            Self::ReadingTicketRetryPending => "reading_ticket_retry_pending",
            Self::ReadingTicketUnresolved => "reading_ticket_unresolved",
            Self::ReadingTicketInvalidOutcome => "reading_ticket_invalid_outcome",
            Self::ReadingTicketLedgerPeakBytes => "reading_ticket_ledger_peak_bytes_lower_bound",
            Self::ReadingDrain => "reading_drain",
            Self::DiscoveryReady => "discovery_ready",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetPhase {
    FileDiscovered,
    OriginalRegistered,
    ReadingDisabled,
    ReadingIneligible,
    ReadingStale,
    ReadingAdded,
    ReadingUnknown,
    ReadingLimited,
    ReadingRegistrationRejected,
    ReadingProviderFailed,
    ReadingCancelled,
    ReadingRetryPending,
    ReadingQueued,
    ReadingAnalysis,
    ReadingAnalysisFailed,
    SnapshotPublished,
    HintRendered,
    Diagnostic,
}

impl TargetPhase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FileDiscovered => "file_discovered",
            Self::OriginalRegistered => "original_registered",
            Self::ReadingDisabled => "reading_disabled",
            Self::ReadingIneligible => "reading_ineligible",
            Self::ReadingStale => "reading_stale",
            Self::ReadingAdded => "reading_added",
            Self::ReadingUnknown => "reading_unknown",
            Self::ReadingLimited => "reading_limited",
            Self::ReadingRegistrationRejected => "reading_registration_rejected",
            Self::ReadingProviderFailed => "reading_provider_failed",
            Self::ReadingCancelled => "reading_cancelled",
            Self::ReadingRetryPending => "reading_retry_pending",
            Self::ReadingQueued => "reading_queued",
            Self::ReadingAnalysis => "reading_analysis",
            Self::ReadingAnalysisFailed => "reading_analysis_failed",
            Self::SnapshotPublished => "snapshot_published",
            Self::HintRendered => "hint_rendered",
            Self::Diagnostic => "diagnostic",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetObservation {
    query_revision: u64,
    store_revision: u64,
    item_revision: Option<u64>,
    evaluation: &'static str,
    rank: Option<usize>,
    displayed_rank: Option<usize>,
    source_state: &'static str,
    representation_state: &'static str,
    source_reading_pending: Option<usize>,
    representation_mask: u8,
    query_term_masks: Vec<u8>,
    term_modes: Vec<u8>,
    term_outcomes: Vec<u8>,
    term_interpretations: Vec<u8>,
    term_typing_corrections: Vec<bool>,
    priority_at_query_start: Option<bool>,
    timing_item_revision: Option<u64>,
    initial_scheduled_us: Option<u128>,
    priority_scheduled_us: Option<u128>,
    update_scheduled_us: Option<u128>,
    evaluation_received_us: Option<u128>,
    first_snapshot_us: Option<u128>,
    coverage: &'static str,
    limitations: usize,
}

impl TargetObservation {
    fn from_diagnostic(diagnostic: &CandidateDiagnostic) -> Self {
        let (evaluation, rank) = match &diagnostic.evaluation {
            CandidateEvaluation::NotRegistered => ("not_registered", None),
            CandidateEvaluation::Pending => ("pending", None),
            CandidateEvaluation::Unmatched => ("unmatched", None),
            CandidateEvaluation::Matched { rank, .. } => ("matched", *rank),
            CandidateEvaluation::Error(_) => ("error", None),
            _ => ("other", None),
        };
        let source_state = match diagnostic.source_state.as_ref() {
            None => "absent",
            Some(SourceState::Loading) => "loading",
            Some(SourceState::Ready) => "ready",
            Some(SourceState::Failed(_)) => "failed",
        };
        let (representation_state, source_reading_pending) =
            match diagnostic.representation_state.as_ref() {
                None => ("absent", None),
                Some(RepresentationState::Disabled) => ("disabled", None),
                Some(RepresentationState::Building { pending, .. }) => ("building", Some(*pending)),
                Some(RepresentationState::Ready { .. }) => ("ready", None),
                Some(RepresentationState::Failed { .. }) => ("failed", None),
            };
        let representation_mask = diagnostic
            .representation_kinds
            .iter()
            .fold(0, |mask, kind| {
                mask | match kind {
                    RepresentationKind::ReadingKana => 1,
                    RepresentationKind::ReadingRomaji => 2,
                    RepresentationKind::ReadingMixed => 16,
                    RepresentationKind::ReadingMixedRomaji => 32,
                    RepresentationKind::GeneratedReadingKana => 64,
                    RepresentationKind::GeneratedReadingRomaji => 128,
                    RepresentationKind::Alias => 4,
                    RepresentationKind::Typing => 8,
                    _ => 0,
                }
            });
        let query_term_masks = diagnostic
            .query_interpretations
            .iter()
            .map(|kinds| {
                kinds.iter().fold(0, |mask, kind| {
                    mask | match kind {
                        InterpretationKind::Literal => 1,
                        InterpretationKind::Kana => 2,
                        InterpretationKind::DictionaryExact => 4,
                        InterpretationKind::DictionaryPrefix => 8,
                    }
                })
            })
            .collect();
        let mut term_modes = Vec::with_capacity(diagnostic.term_evaluations.len());
        let mut term_outcomes = Vec::with_capacity(diagnostic.term_evaluations.len());
        let mut term_interpretations = Vec::with_capacity(diagnostic.term_evaluations.len());
        let mut term_typing_corrections = Vec::with_capacity(diagnostic.term_evaluations.len());
        for term in &diagnostic.term_evaluations {
            term_modes.push(match term.match_kind {
                TermMatch::Fuzzy => 0,
                TermMatch::Contiguous => 1,
            });
            let (outcome, interpretation, typing_correction) = match &term.outcome {
                CandidateTermOutcome::Unmatched => (0, 0, false),
                CandidateTermOutcome::Matched {
                    surface,
                    interpretation,
                    typing_correction,
                    ..
                } => {
                    let surface_code = match surface {
                        CandidateSurface::Original => 1,
                        CandidateSurface::Representation(RepresentationKind::ReadingKana) => 2,
                        CandidateSurface::Representation(RepresentationKind::ReadingRomaji) => 3,
                        CandidateSurface::Representation(RepresentationKind::ReadingMixed) => 6,
                        CandidateSurface::Representation(
                            RepresentationKind::ReadingMixedRomaji,
                        ) => 7,
                        CandidateSurface::Representation(
                            RepresentationKind::GeneratedReadingKana,
                        ) => 9,
                        CandidateSurface::Representation(
                            RepresentationKind::GeneratedReadingRomaji,
                        ) => 10,
                        CandidateSurface::Representation(RepresentationKind::Alias) => 4,
                        CandidateSurface::Representation(RepresentationKind::Typing) => 5,
                        CandidateSurface::Representation(_) => 6,
                        _ => 6,
                    };
                    let interpretation_code = match interpretation {
                        None => 0,
                        Some(InterpretationKind::Literal) => 1,
                        Some(InterpretationKind::Kana) => 2,
                        Some(InterpretationKind::DictionaryExact) => 3,
                        Some(InterpretationKind::DictionaryPrefix) => 4,
                    };
                    (surface_code, interpretation_code, *typing_correction)
                }
                CandidateTermOutcome::Error(_) => (7, 0, false),
                _ => (8, 0, false),
            };
            term_outcomes.push(outcome);
            term_interpretations.push(interpretation);
            term_typing_corrections.push(typing_correction);
        }
        Self {
            query_revision: diagnostic.query_revision.get(),
            store_revision: diagnostic.store_revision.get(),
            item_revision: diagnostic.item_revision.map(|revision| revision.get()),
            evaluation,
            rank,
            displayed_rank: diagnostic.displayed_rank,
            source_state,
            representation_state,
            source_reading_pending,
            representation_mask,
            query_term_masks,
            term_modes,
            term_outcomes,
            term_interpretations,
            term_typing_corrections,
            priority_at_query_start: diagnostic.priority_at_query_start,
            timing_item_revision: diagnostic
                .timing
                .and_then(|timing| timing.item_revision)
                .map(|revision| revision.get()),
            initial_scheduled_us: diagnostic
                .timing
                .and_then(|timing| timing.initial_scheduled)
                .map(|duration| duration.as_micros()),
            priority_scheduled_us: diagnostic
                .timing
                .and_then(|timing| timing.priority_scheduled)
                .map(|duration| duration.as_micros()),
            update_scheduled_us: diagnostic
                .timing
                .and_then(|timing| timing.update_scheduled)
                .map(|duration| duration.as_micros()),
            evaluation_received_us: diagnostic
                .timing
                .and_then(|timing| timing.evaluation_received)
                .map(|duration| duration.as_micros()),
            first_snapshot_us: diagnostic
                .timing
                .and_then(|timing| timing.first_snapshot)
                .map(|duration| duration.as_micros()),
            coverage: match diagnostic.snapshot_coverage {
                Coverage::Complete => "complete",
                Coverage::Partial { .. } => "partial",
            },
            limitations: diagnostic.limitations.len(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Event {
    phase: Phase,
    generation: u64,
    at_us: u128,
    duration_us: u128,
    count: usize,
}

#[derive(Debug, Clone)]
struct TargetEvent {
    phase: TargetPhase,
    generation: u64,
    at_us: u128,
    duration_us: u128,
    count: usize,
    store_revision: Option<u64>,
    rank: Option<usize>,
    observation: Option<TargetObservation>,
}

#[derive(Debug, Default)]
struct EventBuffer {
    events: Vec<Event>,
    dropped: usize,
    terminal_events: Vec<Event>,
    target_events: Vec<TargetEvent>,
    target_dropped: usize,
    last_target_observation: Option<(u64, TargetObservation)>,
    first_hint_generation: Option<u64>,
}

pub(crate) struct CliTrace {
    started: Instant,
    target_key: Option<OsString>,
    buffer: Mutex<EventBuffer>,
}

impl fmt::Debug for CliTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliTrace")
            .field("target_tracking", &self.target_key.is_some())
            .finish_non_exhaustive()
    }
}

impl CliTrace {
    pub(crate) fn new(target_key: Option<OsString>) -> Self {
        Self {
            started: Instant::now(),
            target_key,
            buffer: Mutex::new(EventBuffer::default()),
        }
    }

    pub(crate) fn target_key(&self) -> Option<&OsStr> {
        self.target_key.as_deref()
    }

    pub(crate) fn is_target_key(&self, key: &OsStr) -> bool {
        self.target_key.as_deref() == Some(key)
    }

    pub(crate) fn record(&self, phase: Phase, generation: u64, duration: Duration, count: usize) {
        let at_us = self.started.elapsed().as_micros();
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if buffer.events.len() >= MAX_EVENTS {
            buffer.dropped += 1;
            return;
        }
        buffer.events.push(Event {
            phase,
            generation,
            at_us,
            duration_us: duration.as_micros(),
            count,
        });
    }

    /// Keep the final ticket ledger summary even when high-volume timing
    /// events have filled the ordinary trace buffer.
    pub(crate) fn record_terminal(
        &self,
        phase: Phase,
        generation: u64,
        duration: Duration,
        count: usize,
    ) {
        let at_us = self.started.elapsed().as_micros();
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        buffer.terminal_events.push(Event {
            phase,
            generation,
            at_us,
            duration_us: duration.as_micros(),
            count,
        });
    }

    pub(crate) fn record_target(
        &self,
        phase: TargetPhase,
        generation: u64,
        duration: Duration,
        count: usize,
        store_revision: Option<u64>,
        rank: Option<usize>,
    ) {
        if self.target_key.is_none() {
            return;
        }
        let at_us = self.started.elapsed().as_micros();
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if phase == TargetPhase::HintRendered {
            if buffer.first_hint_generation == Some(generation) {
                return;
            }
            buffer.first_hint_generation = Some(generation);
        }
        if buffer.target_events.len() >= MAX_TARGET_EVENTS {
            buffer.target_dropped += 1;
            return;
        }
        buffer.target_events.push(TargetEvent {
            phase,
            generation,
            at_us,
            duration_us: duration.as_micros(),
            count,
            store_revision,
            rank,
            observation: None,
        });
    }

    pub(crate) fn record_target_diagnostic(
        &self,
        generation: u64,
        diagnostic: &CandidateDiagnostic,
        duration: Duration,
    ) {
        if self.target_key.is_none() || !diagnostic.snapshot_current {
            return;
        }
        let observation = TargetObservation::from_diagnostic(diagnostic);
        let at_us = self.started.elapsed().as_micros();
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if buffer.last_target_observation.as_ref() == Some(&(generation, observation.clone())) {
            return;
        }
        buffer.last_target_observation = Some((generation, observation.clone()));
        if buffer.target_events.len() >= MAX_TARGET_EVENTS {
            buffer.target_dropped += 1;
            return;
        }
        buffer.target_events.push(TargetEvent {
            phase: TargetPhase::Diagnostic,
            generation,
            at_us,
            duration_us: duration.as_micros(),
            count: 1,
            store_revision: Some(observation.store_revision),
            rank: observation.rank,
            observation: Some(observation),
        });
    }

    pub(crate) fn write_to(&self, path: &Path) -> io::Result<()> {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut output = BufWriter::new(File::create(path)?);
        writeln!(
            output,
            "{{\"schema\":\"{SCHEMA}\",\"type\":\"config\",\"events\":{},\"dropped\":{},\"terminal_events\":{},\"target_tracking\":{},\"target_events\":{},\"target_dropped\":{}}}",
            buffer.events.len() + buffer.terminal_events.len(),
            buffer.dropped,
            buffer.terminal_events.len(),
            self.target_key.is_some(),
            buffer.target_events.len(),
            buffer.target_dropped,
        )?;
        for event in buffer.events.iter().chain(&buffer.terminal_events) {
            writeln!(
                output,
                "{{\"schema\":\"{SCHEMA}\",\"type\":\"event\",\"phase\":\"{}\",\"generation\":{},\"at_us\":{},\"duration_us\":{},\"count\":{}}}",
                event.phase.as_str(),
                event.generation,
                event.at_us,
                event.duration_us,
                event.count,
            )?;
        }
        for event in &buffer.target_events {
            write!(
                output,
                "{{\"schema\":\"{SCHEMA}\",\"type\":\"target_event\",\"phase\":\"{}\",\"generation\":{},\"at_us\":{},\"duration_us\":{},\"count\":{}",
                event.phase.as_str(),
                event.generation,
                event.at_us,
                event.duration_us,
                event.count,
            )?;
            if let Some(revision) = event.store_revision {
                write!(output, ",\"store_revision\":{revision}")?;
            }
            if let Some(rank) = event.rank {
                write!(output, ",\"rank\":{rank}")?;
            }
            if let Some(observation) = &event.observation {
                write!(
                    output,
                    ",\"query_revision\":{},\"item_revision\":{},\"evaluation\":\"{}\",\"displayed_rank\":{},\"source_state\":\"{}\",\"representation_state\":\"{}\",\"source_reading_pending\":{},\"representation_mask\":{},\"query_term_masks\":{:?},\"term_modes\":{:?},\"term_outcomes\":{:?},\"term_interpretations\":{:?},\"term_typing_corrections\":{:?},\"priority_at_query_start\":{},\"timing_item_revision\":{},\"initial_scheduled_us\":{},\"priority_scheduled_us\":{},\"update_scheduled_us\":{},\"evaluation_received_us\":{},\"first_snapshot_us\":{},\"coverage\":\"{}\",\"limitations\":{}",
                    observation.query_revision,
                    json_optional(observation.item_revision),
                    observation.evaluation,
                    json_optional(observation.displayed_rank),
                    observation.source_state,
                    observation.representation_state,
                    json_optional(observation.source_reading_pending),
                    observation.representation_mask,
                    observation.query_term_masks,
                    observation.term_modes,
                    observation.term_outcomes,
                    observation.term_interpretations,
                    observation.term_typing_corrections,
                    json_optional(observation.priority_at_query_start),
                    json_optional(observation.timing_item_revision),
                    json_optional(observation.initial_scheduled_us),
                    json_optional(observation.priority_scheduled_us),
                    json_optional(observation.update_scheduled_us),
                    json_optional(observation.evaluation_received_us),
                    json_optional(observation.first_snapshot_us),
                    observation.coverage,
                    observation.limitations,
                )?;
            }
            writeln!(output, "}}")?;
        }
        output.flush()
    }
}

fn json_optional<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn target_trace_keeps_the_selected_file_name_out_of_the_output() {
        let private_name = OsString::from("個人情報.txt");
        let trace = CliTrace::new(Some(private_name.clone()));
        assert!(!format!("{trace:?}").contains("個人情報"));
        assert!(trace.is_target_key(&private_name));
        assert!(!trace.is_target_key(OsStr::new("other.txt")));
        trace.record_target(
            TargetPhase::FileDiscovered,
            0,
            Duration::ZERO,
            1,
            None,
            None,
        );
        for _ in 0..2 {
            trace.record_target(TargetPhase::HintRendered, 1, Duration::ZERO, 1, None, None);
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current time")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kasane-cli-private-trace-{}-{nonce}.ndjson",
            std::process::id()
        ));
        trace.write_to(&path).expect("write local trace");
        let output = fs::read_to_string(&path).expect("read local trace");
        fs::remove_file(path).expect("remove local trace");
        assert!(!output.contains("個人情報"));
        assert!(output.contains("\"target_tracking\":true"));
        assert!(output.contains("\"target_events\":2"));
        assert!(output.contains("\"phase\":\"file_discovered\""));
        assert!(output.contains("\"phase\":\"hint_rendered\""));
    }

    #[test]
    fn terminal_ticket_summary_survives_a_full_timing_trace() {
        let trace = CliTrace::new(None);
        {
            let mut buffer = trace.buffer.lock().expect("trace buffer");
            buffer.events = vec![
                Event {
                    phase: Phase::ReadingAnalysis,
                    generation: 0,
                    at_us: 0,
                    duration_us: 0,
                    count: 1,
                };
                MAX_EVENTS
            ];
        }
        trace.record(Phase::ReadingAnalysis, 0, Duration::ZERO, 1);
        trace.record_terminal(Phase::ReadingTicketUnresolved, 0, Duration::ZERO, 17);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current time")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kasane-cli-terminal-trace-{}-{nonce}.ndjson",
            std::process::id()
        ));
        trace.write_to(&path).expect("write full trace");
        let output = fs::read_to_string(&path).expect("read full trace");
        fs::remove_file(path).expect("remove full trace");
        assert!(
            output
                .lines()
                .next()
                .expect("header")
                .contains("\"dropped\":1")
        );
        assert!(
            output
                .lines()
                .last()
                .expect("terminal event")
                .contains("\"phase\":\"reading_ticket_unresolved\"")
        );
        assert!(
            output
                .lines()
                .last()
                .expect("terminal event")
                .contains("\"count\":17")
        );
    }
}
