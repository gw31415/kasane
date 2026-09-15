//! Dynamic Migemo–fuzzy search with immutable, revisioned snapshots.

mod align;
mod enrich;
mod index;
mod input_typo;
mod japanese;
mod model;
mod normalize;
mod query;
mod rank;
mod representation;
#[cfg(feature = "migemo")]
mod romaji;
mod runtime;
mod store;
mod typo;

pub use enrich::{
    ENRICHMENT_QUEUE_CAPACITY, EnqueueStatus, EnrichmentError, EnrichmentQueue, EnrichmentReceipt,
};
pub use input_typo::{InputTypoCosts, InputTypoLimits, TypoExpanding};
#[cfg(feature = "migemo")]
pub use japanese::{DictionarySegmentation, MigemoError, ReadingVariants, RustMigemo};
pub use japanese::{Expansion, ExpansionError, JapaneseExpander, LiteralOnly, StaticExpander};
pub use model::{
    AlignmentCosts, ApplyAck, Batch, Coverage, EngineConfig, FeatureCosts, FieldId, FieldInput,
    Highlight, InterpretationKind, Item, ItemId, ItemRevision, Limitation, MatchEvidence,
    MatchQuality, MemoryDiagnostics, Mutation, Normalization, ProducerEpoch, QueryRevision,
    RankTier, ReplaceMode, RepresentationState, Score, SearchDiagnostics, SearchProfile,
    SearchResult, SessionId, Snapshot, SnapshotSequence, SourceId, SourceState, StoreLimits,
    StoreRevision, TransformationReason, VersionStamp,
};
pub use query::{
    CompileError, QueryCompiler, QueryInputState, QueryLimits, QueryPlan, QueryProgram, QueryTerm,
    TermMatch,
};
pub use representation::{
    CandidateText, Confidence, ManualRepresentationProvider, OriginSpan, ProviderIdentity,
    RepresentationError, RepresentationInput, RepresentationKind, RepresentationLimits,
    RepresentationProvider, validate_representation,
};
#[cfg(feature = "migemo")]
pub use romaji::{RomajiTable, RomajiTableBuilder, RomajiTableError};
pub use runtime::{
    CandidateCounterfactual, CandidateCounterfactualDiagnostic, CandidateDiagnostic,
    CandidateEvaluation, CandidateProbeOutcome, CandidateSurface, CandidateTermDiagnostic,
    CandidateTermOutcome, CandidateTiming, Engine, EngineError, PendingQuery, Producer,
    ReplaceSession, Source, Subscription,
};
pub use store::StoreError;
pub use typo::{
    TypoConfig, TypoCosts, TypoError, TypoLimits, TypoMatch, TypoOperation, TypoStep,
    match_romaji_typo, match_romaji_typo_cancellable,
};
