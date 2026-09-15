//! Optional, local phase tracing for the sample interactive CLI.
//! Records timings and counts only; file names and query contents are omitted.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SCHEMA: &str = "kasane.cli-phase-trace.v1";
const MAX_EVENTS: usize = 100_000;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Phase {
    Input,
    QuerySubmit,
    QueryReady,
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
    DiscoveryBatchBuild,
    OriginalRegister,
    ReadingQueueAdmission,
    ReadingProviderInit,
    ReadingQueueStart,
    ReadingAnalysis,
    ReadingDrain,
    DiscoveryReady,
}

impl Phase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::QuerySubmit => "query_submit",
            Self::QueryReady => "query_ready",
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
            Self::DiscoveryBatchBuild => "discovery_batch_build",
            Self::OriginalRegister => "original_register",
            Self::ReadingQueueAdmission => "reading_queue_admission",
            Self::ReadingProviderInit => "reading_provider_init",
            Self::ReadingQueueStart => "reading_queue_start",
            Self::ReadingAnalysis => "reading_analysis",
            Self::ReadingDrain => "reading_drain",
            Self::DiscoveryReady => "discovery_ready",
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

#[derive(Debug, Default)]
struct EventBuffer {
    events: Vec<Event>,
    dropped: usize,
}

#[derive(Debug)]
pub(crate) struct CliTrace {
    started: Instant,
    buffer: Mutex<EventBuffer>,
}

impl CliTrace {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            buffer: Mutex::new(EventBuffer::default()),
        }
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

    pub(crate) fn write_to(&self, path: &Path) -> io::Result<()> {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut output = BufWriter::new(File::create(path)?);
        writeln!(
            output,
            "{{\"schema\":\"{SCHEMA}\",\"type\":\"config\",\"events\":{},\"dropped\":{}}}",
            buffer.events.len(),
            buffer.dropped,
        )?;
        for event in &buffer.events {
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
        output.flush()
    }
}
