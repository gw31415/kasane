//! Dynamic Migemo–fuzzy search with immutable, revisioned snapshots.

mod align;
mod enrich;
mod evaluations;
mod index;
mod input_typo;
mod japanese;
mod joint;
mod model;
mod normalize;
mod query;
mod rank;
mod representation;
#[cfg_attr(not(feature = "migemo"), allow(dead_code))]
mod romaji;
mod runtime;
mod store;
mod typo;

pub use enrich::{
    ENRICHMENT_QUEUE_CAPACITY, EnqueueStatus, EnrichmentCancellation, EnrichmentError,
    EnrichmentOutcome, EnrichmentQueue, EnrichmentReceipt,
};
pub use input_typo::{InputTypoCosts, InputTypoLimits, TypoExpanding};
#[doc(hidden)]
pub use japanese::SharedExpansion;
#[cfg(feature = "migemo")]
pub use japanese::{DictionarySegmentation, MigemoError, RustMigemo};
pub use japanese::{
    Expansion, ExpansionError, JapaneseExpander, LiteralOnly, ReadingVariants, RomanKanaExpander,
    StaticExpander,
};
pub use model::{
    AlignmentCosts, AndAggregation, ApplyAck, Batch, Coverage, EngineConfig, FeatureCosts, FieldId,
    FieldInput, Highlight, InterpretationKind, Item, ItemId, ItemRevision, Limitation,
    MatchEvidence, MatchQuality, MemoryDiagnostics, Mutation, Normalization, ProducerEpoch,
    QueryRevision, RankTier, ReplaceMode, RepresentationState, Score, SearchDiagnostics,
    SearchProfile, SearchResult, SessionId, Snapshot, SnapshotSequence, SourceId, SourceState,
    StoreLimits, StoreRevision, TransformationReason, VersionStamp,
};
pub use query::{
    CompileError, QueryCompiler, QueryInputState, QueryLimits, QueryPlan, QueryProgram, QueryTerm,
    TermMatch,
};
pub use representation::{
    CandidateText, Confidence, MAX_GENERATED_READING_CONFIDENCE_BASIS_POINTS,
    ManualRepresentationProvider, OriginSpan, ProviderIdentity, RepresentationError,
    RepresentationInput, RepresentationKind, RepresentationLimits, RepresentationProvider,
    validate_representation,
};
pub use romaji::{
    RomajiConversionSpan, RomajiIncrementalDiagnostics, RomajiTable, RomajiTableBuilder,
    RomajiTableError, RomanizedReading, romanize_standard_reading,
};
pub use runtime::{
    CandidateCounterfactual, CandidateCounterfactualDiagnostic, CandidateDiagnostic,
    CandidateEvaluation, CandidateProbeOutcome, CandidateSurface, CandidateTermDiagnostic,
    CandidateTermOutcome, CandidateTiming, Engine, EngineError, PendingQuery, Producer,
    QueryOptions, ReplaceSession, Source, Subscription,
};
pub use store::StoreError;
pub use typo::{
    TypoConfig, TypoCosts, TypoError, TypoLimits, TypoMatch, TypoOperation, TypoStep,
    match_romaji_typo, match_romaji_typo_cancellable,
};
