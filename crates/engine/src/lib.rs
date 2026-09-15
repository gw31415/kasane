//! Dynamic Migemo–fuzzy search with immutable, revisioned snapshots.

mod align;
mod japanese;
mod model;
mod normalize;
mod query;
mod rank;
#[cfg(feature = "migemo")]
mod romaji;
mod runtime;
mod store;

#[cfg(feature = "migemo")]
pub use japanese::{DictionarySegmentation, MigemoError, ReadingVariants, RustMigemo};
pub use japanese::{Expansion, ExpansionError, JapaneseExpander, LiteralOnly, StaticExpander};
pub use model::{
    AlignmentCosts, ApplyAck, Batch, Coverage, EngineConfig, FieldId, FieldInput, Highlight,
    InterpretationKind, Item, ItemId, ItemRevision, Limitation, Mutation, Normalization,
    ProducerEpoch, QueryRevision, ReplaceMode, Score, SearchProfile, SearchResult, SessionId,
    Snapshot, SnapshotSequence, SourceId, SourceState, StoreLimits, StoreRevision,
};
pub use query::{CompileError, QueryCompiler, QueryLimits, QueryProgram};
#[cfg(feature = "migemo")]
pub use romaji::{RomajiTable, RomajiTableBuilder, RomajiTableError};
pub use runtime::{
    Engine, EngineError, PendingQuery, Producer, ReplaceSession, Source, Subscription,
};
pub use store::StoreError;
