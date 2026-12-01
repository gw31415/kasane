//! C ABI for the kasane search engine.
//!
//! `include/kasane.h` is generated from this file by cbindgen (see
//! `cbindgen.toml` and `tests/header.rs`), so the doc comments here are the
//! C documentation. In short:
//!
//! - Strings go in as a pointer and a byte length and need no NUL. A null
//!   pointer is accepted for an empty string.
//! - A function that can fail returns [`KASANE_OK`] (or [`KASANE_TIMEOUT`] /
//!   [`KASANE_SUPERSEDED`] / [`KASANE_TOO_MANY_EXPANSIONS`]), or [`KASANE_ERROR`] after writing a message that the caller frees with
//!   `kasane_string_free` to its `err` argument (when that is not null).
//! - Every handle is created by a `kasane_*_new` or `kasane_*_create_*`
//!   function and released by its `kasane_*_free` function.
//! - Pointers read out of a snapshot stay valid until that snapshot is freed.
//!
//! Item keys are bytes (`OsStr` on Unix); this crate targets Unix only.
#![allow(clippy::missing_safety_doc)]

use std::ffi::{CString, OsString, c_char};
use std::num::NonZeroUsize;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use kasane_engine::{
    Batch, CompileError, Coverage, Engine, EngineConfig, EngineError, Expansion, ExpansionError,
    Item, JapaneseExpander, LiteralOnly, QueryOptions, ReplaceMode, ReplaceSession, RomajiTable,
    RomajiTableBuilder, RomanKanaExpander, SharedExpansion, Snapshot, Source, SourceState,
    Subscription, TypoConfig,
};
#[cfg(feature = "reading")]
use kasane_engine::{CandidateText, FieldId, RepresentationProvider};
#[cfg(feature = "migemo")]
use kasane_engine::{DictionarySegmentation, RustMigemo, TypoExpanding};
#[cfg(feature = "reading")]
use kasane_reading::TextReadingProvider;

/// The call succeeded.
pub const KASANE_OK: i32 = 0;
/// The call failed; the message is in `err`.
pub const KASANE_ERROR: i32 = -1;
/// A wait ended without a new snapshot.
pub const KASANE_TIMEOUT: i32 = 1;
/// A newer query replaced this one before its first snapshot was published.
pub const KASANE_SUPERSEDED: i32 = 2;
/// A term of the query has more readings than the engine expands (a short
/// romaji with a large Migemo dictionary, say); no snapshot answers it.
pub const KASANE_TOO_MANY_EXPANSIONS: i32 = 3;

/// Bumped whenever a function or a struct of `kasane.h` changes.
pub const KASANE_ABI_VERSION: u32 = 3;

/// Source state for `kasane_source_set_state()`: items are still arriving.
pub const KASANE_SOURCE_LOADING: u32 = 0;
/// Source state for `kasane_source_set_state()`: all items have arrived.
pub const KASANE_SOURCE_READY: u32 = 1;
/// Source state for `kasane_source_set_state()`: loading failed (give a message).
pub const KASANE_SOURCE_FAILED: u32 = 2;

/// Replace mode for `kasane_source_begin_replace()`: changes show as they come.
pub const KASANE_REPLACE_LIVE: u32 = 0;
/// Replace mode for `kasane_source_begin_replace()`: changes show at commit.
pub const KASANE_REPLACE_ATOMIC: u32 = 1;

/// Terms shorter than this many Unicode scalars skip Migemo by default, as in
/// the kasane CLI: short input stays on the literal path while it is typed.
const DEFAULT_MIN_MIGEMO_TERM_CHARS: usize = 3;

// ---------------------------------------------------------------------------
// Helpers

type Status = Result<i32, String>;

unsafe fn set_error(err: *mut *mut c_char, message: &str) {
    if err.is_null() {
        return;
    }
    let message = CString::new(message.replace('\0', " ")).unwrap_or_default();
    // SAFETY: the caller passes either null (checked above) or a writable
    // pointer to a `char *`.
    unsafe { *err = message.into_raw() };
}

/// Runs BODY, turning an `Err` or a panic into `KASANE_ERROR` and a message.
unsafe fn guard(err: *mut *mut c_char, body: impl FnOnce() -> Status) -> i32 {
    if !err.is_null() {
        // SAFETY: see `set_error`.
        unsafe { *err = ptr::null_mut() };
    }
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(code)) => code,
        Ok(Err(message)) => {
            // SAFETY: see `set_error`.
            unsafe { set_error(err, &message) };
            KASANE_ERROR
        }
        Err(_) => {
            // SAFETY: see `set_error`.
            unsafe { set_error(err, "kasane: internal panic") };
            KASANE_ERROR
        }
    }
}

/// The bytes at PTR..PTR+LEN; null is accepted for an empty slice.
unsafe fn bytes<'a>(ptr: *const u8, len: usize, what: &str) -> Result<&'a [u8], String> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(format!("{what}: null pointer with a non-zero length"));
    }
    // SAFETY: the caller guarantees PTR points to LEN readable bytes that
    // outlive this call.
    Ok(unsafe { slice::from_raw_parts(ptr, len) })
}

unsafe fn text<'a>(ptr: *const u8, len: usize, what: &str) -> Result<&'a str, String> {
    // SAFETY: forwarded from the caller.
    let raw = unsafe { bytes(ptr, len, what)? };
    std::str::from_utf8(raw).map_err(|_| format!("{what} is not valid UTF-8"))
}

unsafe fn handle<'a, T>(ptr: *const T, what: &str) -> Result<&'a T, String> {
    // SAFETY: the caller passes null or a live handle made by this crate.
    unsafe { ptr.as_ref() }.ok_or_else(|| format!("{what} is null"))
}

unsafe fn handle_mut<'a, T>(ptr: *mut T, what: &str) -> Result<&'a mut T, String> {
    // SAFETY: the caller passes null or a live handle made by this crate,
    // not used by another thread during the call.
    unsafe { ptr.as_mut() }.ok_or_else(|| format!("{what} is null"))
}

unsafe fn write_out<T>(out: *mut T, value: T) {
    if !out.is_null() {
        // SAFETY: the caller passes null or a writable pointer.
        unsafe { out.write(value) };
    }
}

unsafe fn give<T>(out: *mut *mut T, value: T, what: &str) -> Status {
    if out.is_null() {
        return Err(format!("{what}: the output pointer is null"));
    }
    // SAFETY: checked non-null above; the caller passes a writable pointer.
    unsafe { out.write(Box::into_raw(Box::new(value))) };
    Ok(KASANE_OK)
}

unsafe fn free<T>(ptr: *mut T) {
    if !ptr.is_null() {
        // SAFETY: PTR was made by `Box::into_raw` in this crate and is freed
        // once, as the header requires.
        drop(unsafe { Box::from_raw(ptr) });
    }
}

/// The `KASANE_ABI_VERSION` this library was built with.
#[unsafe(no_mangle)]
pub extern "C" fn kasane_abi_version() -> u32 {
    KASANE_ABI_VERSION
}

/// Frees a message written to an ERR argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: S was made by `CString::into_raw` in this crate.
        drop(unsafe { CString::from_raw(s) });
    }
}

// ---------------------------------------------------------------------------
// Expander

#[derive(Debug, Clone)]
enum ExpanderChoice {
    Literal,
    RomanKana,
    #[cfg(feature = "migemo")]
    Migemo {
        dictionary: OsString,
        min_term_chars: usize,
    },
}

#[derive(Debug)]
enum FfiExpander {
    Literal(LiteralOnly),
    RomanKana(RomanKanaExpander),
    #[cfg(feature = "migemo")]
    Migemo {
        expander: Box<TypoExpanding<RustMigemo>>,
        min_term_chars: usize,
    },
}

impl FfiExpander {
    fn load(choice: &ExpanderChoice, table: RomajiTable) -> Result<Self, String> {
        Ok(match choice {
            ExpanderChoice::Literal => Self::Literal(LiteralOnly),
            ExpanderChoice::RomanKana => Self::RomanKana(RomanKanaExpander::with_table(table)),
            #[cfg(feature = "migemo")]
            ExpanderChoice::Migemo {
                dictionary,
                min_term_chars,
            } => {
                let path = std::path::PathBuf::from(dictionary);
                let expander = RustMigemo::load(&path)
                    .map_err(|error| format!("cannot load dictionary {}: {error}", path.display()))?
                    .with_romaji_table(table)
                    .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
                Self::Migemo {
                    expander: Box::new(TypoExpanding::new(expander)),
                    min_term_chars: *min_term_chars,
                }
            }
        })
    }
}

/// Dispatches to the chosen expander. Migemo skips terms shorter than
/// `min_term_chars`, which then stay on the query compiler's literal path.
macro_rules! dispatch {
    ($self:ident, $term:expr, $short:expr, |$e:ident| $call:expr) => {
        match $self {
            FfiExpander::Literal($e) => $call,
            FfiExpander::RomanKana($e) => $call,
            #[cfg(feature = "migemo")]
            FfiExpander::Migemo {
                expander: $e,
                min_term_chars,
            } => {
                if $term.chars().count() >= *min_term_chars {
                    $call
                } else {
                    $short
                }
            }
        }
    };
}

impl JapaneseExpander for FfiExpander {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        dispatch!(self, term, Ok(()), |e| e.expand(term, emit))
    }

    fn expand_for_query(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        dispatch!(self, term, Ok(()), |e| e.expand_for_query(
            term,
            emit,
            emit_shared
        ))
    }

    fn shared_expansions_for_query(
        &self,
        term: &str,
        emit_shared: &mut dyn FnMut(SharedExpansion) -> bool,
    ) -> Result<(), ExpansionError> {
        dispatch!(self, term, Ok(()), |e| e
            .shared_expansions_for_query(term, emit_shared))
    }

    fn shared_mixed_kana_segments<'a>(&'a self, term: &'a str) -> Option<Vec<Vec<&'a str>>> {
        dispatch!(self, term, None, |e| e.shared_mixed_kana_segments(term))
    }

    fn generation(&self) -> u64 {
        match self {
            Self::Literal(e) => e.generation(),
            Self::RomanKana(e) => e.generation(),
            #[cfg(feature = "migemo")]
            Self::Migemo { expander, .. } => expander.generation(),
        }
    }

    fn retained_payload_bytes(&self) -> Option<usize> {
        match self {
            Self::Literal(e) => e.retained_payload_bytes(),
            Self::RomanKana(e) => e.retained_payload_bytes(),
            #[cfg(feature = "migemo")]
            Self::Migemo { expander, .. } => expander.retained_payload_bytes(),
        }
    }
}

// ---------------------------------------------------------------------------
// Options

pub struct KasaneOptions {
    config: EngineConfig,
    indexed: bool,
    expander: ExpanderChoice,
    /// The IPADIC dictionary for kana readings, if readings are on.
    readings: Option<String>,
    /// Edits of the standard romaji table, in order (RomajiTableBuilder).
    romaji_rules: Vec<(RomajiRuleOp, String, String)>,
}

impl KasaneOptions {
    fn romaji_table(&self) -> Result<RomajiTable, String> {
        if self.romaji_rules.is_empty() {
            return Ok(RomajiTable::standard());
        }
        self.romaji_rules
            .iter()
            .fold(
                RomajiTableBuilder::standard(),
                |b, (op, key, kana)| match op {
                    RomajiRuleOp::Add => b.add(key.as_str(), [kana.as_str()]),
                    RomajiRuleOp::Replace => b.replace(key.as_str(), [kana.as_str()]),
                    RomajiRuleOp::Remove => b.remove(key.as_str()),
                },
            )
            .build()
            .map_err(|error| format!("invalid romaji rule: {error}"))
    }
}

impl Default for KasaneOptions {
    fn default() -> Self {
        Self {
            config: EngineConfig::default(),
            indexed: true,
            expander: ExpanderChoice::RomanKana,
            readings: None,
            romaji_rules: Vec::new(),
        }
    }
}

/// Creates options with the defaults: indexed engine, romaji-to-kana expansion
/// without a dictionary, 50 results, one search worker per CPU, kasane's
/// default search profile.
#[unsafe(no_mangle)]
pub extern "C" fn kasane_options_new() -> *mut KasaneOptions {
    Box::into_raw(Box::new(KasaneOptions::default()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_free(options: *mut KasaneOptions) {
    // SAFETY: forwarded from the caller.
    unsafe { free(options) };
}

unsafe fn with_options(
    options: *mut KasaneOptions,
    err: *mut *mut c_char,
    body: impl FnOnce(&mut KasaneOptions) -> Result<(), String>,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            body(handle_mut(options, "options")?)?;
            Ok(KASANE_OK)
        })
    }
}

fn non_zero(value: u32, what: &str) -> Result<NonZeroUsize, String> {
    usize::try_from(value)
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| format!("{what} must be greater than zero"))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_set_worker_count(
    options: *mut KasaneOptions,
    count: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.config.worker_count = non_zero(count, "worker count")?;
            Ok(())
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_set_result_limit(
    options: *mut KasaneOptions,
    limit: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.config.result_limit = non_zero(limit, "result limit")?;
            Ok(())
        })
    }
}

/// An indexed engine evaluates likely candidates first, then completes the
/// same full scan.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_set_indexed(
    options: *mut KasaneOptions,
    indexed: bool,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.indexed = indexed;
            Ok(())
        })
    }
}

/// The original text only: no romaji or dictionary expansion.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_use_literal(
    options: *mut KasaneOptions,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.expander = ExpanderChoice::Literal;
            Ok(())
        })
    }
}

/// Gives items the kana reading of their kanji, from morphological analysis
/// with the Lindera IPADIC dictionary at DICTIONARY (loaded by
/// `kasane_engine_new()`): the directory of an unpacked `lindera-ipadic-*.zip`
/// release, or `embedded://ipadic` for a library built with it. A kana or
/// romaji query then matches the words of the text by their reading: `kensa`
/// reaches 検索 and `atukai` all of 扱い, without a Migemo dictionary. An
/// empty DICTIONARY turns readings off (the default). Fails for a library
/// built without the `reading` feature.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_use_readings(
    options: *mut KasaneOptions,
    dictionary: *const u8,
    dictionary_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let dictionary = if dictionary_len == 0 {
                ""
            } else {
                text(dictionary, dictionary_len, "dictionary")?
            };
            if !dictionary.is_empty() && !cfg!(feature = "reading") {
                return Err("readings need kasane-ffi built with the `reading` feature".to_owned());
            }
            o.readings = (!dictionary.is_empty()).then(|| dictionary.to_owned());
            Ok(())
        })
    }
}

/// How `kasane_options_romaji_rule()` edits the romaji table
/// (`RomajiTableBuilder` of kasane-engine).
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomajiRuleOp {
    /// KEY also gives KANA, besides what it gave.
    Add = 0,
    /// KEY gives KANA only (an input method's own rule, as `ca` -> `か`).
    Replace = 1,
    /// KEY gives nothing (KANA is ignored).
    Remove = 2,
}

/// Edits the table that reads romaji as kana (with RomanKana and Migemo),
/// which starts as the standard one; the edits apply in the order made. An
/// input method's table, such as skkeleton's, is a Replace for each of its
/// rules.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_romaji_rule(
    options: *mut KasaneOptions,
    op: i32,
    key: *const u8,
    key_len: usize,
    kana: *const u8,
    kana_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let op = match op {
                0 => RomajiRuleOp::Add,
                1 => RomajiRuleOp::Replace,
                2 => RomajiRuleOp::Remove,
                _ => return Err(format!("unknown romaji rule op {op}")),
            };
            let key = text(key, key_len, "romaji key")?;
            let kana = if kana_len == 0 {
                ""
            } else {
                text(kana, kana_len, "kana")?
            };
            if key.is_empty() || (op != RomajiRuleOp::Remove && kana.is_empty()) {
                return Err("romaji rule needs a key and kana".to_owned());
            }
            o.romaji_rules.push((op, key.to_owned(), kana.to_owned()));
            // Fail here, not at kasane_engine_new(), for a rule the table refuses.
            o.romaji_table().map(|_| ())
        })
    }
}

/// Romaji is also read as kana (the default).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_use_roman_kana(
    options: *mut KasaneOptions,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.expander = ExpanderChoice::RomanKana;
            Ok(())
        })
    }
}

/// Migemo with the compact dictionary at DICTIONARY (loaded by
/// `kasane_engine_new()`). Terms of fewer than MIN_TERM_CHARS Unicode scalars
/// skip the dictionary; 0 means 3.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_use_migemo(
    options: *mut KasaneOptions,
    dictionary: *const u8,
    dictionary_len: usize,
    min_term_chars: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let path = bytes(dictionary, dictionary_len, "dictionary path")?;
            if path.is_empty() {
                return Err("dictionary path is empty".to_owned());
            }
            #[cfg(feature = "migemo")]
            {
                let min_term_chars = match min_term_chars {
                    0 => DEFAULT_MIN_MIGEMO_TERM_CHARS,
                    n => usize::try_from(n).map_err(|_| "min term chars too large")?,
                };
                o.expander = ExpanderChoice::Migemo {
                    dictionary: OsString::from_vec(path.to_vec()),
                    min_term_chars,
                };
                Ok(())
            }
            #[cfg(not(feature = "migemo"))]
            {
                let _ = (o, min_term_chars, DEFAULT_MIN_MIGEMO_TERM_CHARS);
                Err("this build of kasane has no Migemo support".to_owned())
            }
        })
    }
}

/// Ranking cost added to a match in FIELD (lower ranks higher).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_set_field_cost(
    options: *mut KasaneOptions,
    field: *const u8,
    field_len: usize,
    cost: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let field = text(field, field_len, "field")?;
            o.config.profile = std::mem::take(&mut o.config.profile).field_cost(field, cost);
            Ok(())
        })
    }
}

/// Cost of fields without `kasane_options_set_field_cost()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_set_default_field_cost(
    options: *mut KasaneOptions,
    cost: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.config.profile = std::mem::take(&mut o.config.profile).default_field_cost(cost);
            Ok(())
        })
    }
}

/// A single-term byte-exact match in FIELD ranks first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_protect_original_exact(
    options: *mut KasaneOptions,
    field: *const u8,
    field_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let field = text(field, field_len, "field")?;
            o.config.profile = std::mem::take(&mut o.config.profile).protect_original_exact(field);
            Ok(())
        })
    }
}

/// Bounded typo correction of romaji readings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_enable_romaji_typo(
    options: *mut KasaneOptions,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            o.config.profile =
                std::mem::take(&mut o.config.profile).romaji_typo(TypoConfig::default());
            Ok(())
        })
    }
}

/// One-edit typo correction of long ASCII identifiers in FIELD.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_options_enable_identifier_typo(
    options: *mut KasaneOptions,
    field: *const u8,
    field_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        with_options(options, err, |o| {
            let field = text(field, field_len, "field")?;
            o.config.profile = std::mem::take(&mut o.config.profile)
                .identifier_typo_field(field, TypoConfig::for_ascii_identifier());
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Engine

pub struct KasaneEngine {
    engine: Engine,
    max_batch: usize,
    readings: Readings,
}

/// The reading provider shared by an engine's sources, if readings are on.
#[cfg(feature = "reading")]
type Readings = Option<Arc<TextReadingProvider>>;
#[cfg(not(feature = "reading"))]
type Readings = Option<Arc<()>>;

impl Drop for KasaneEngine {
    fn drop(&mut self) {
        // A bounded join of the coordinator; the error (a timeout) has nowhere
        // to go, and the threads stop on their own once the queue closes.
        let _ = self.engine.shutdown();
    }
}

/// Creates an engine. OPTIONS may be NULL for the defaults; it is not taken
/// over.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_new(
    options: *const KasaneOptions,
    out: *mut *mut KasaneEngine,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let default;
            let options = if options.is_null() {
                default = KasaneOptions::default();
                &default
            } else {
                handle(options, "options")?
            };
            let expander = FfiExpander::load(&options.expander, options.romaji_table()?)?;
            let config = options.config.clone();
            let max_batch = config.store_limits.max_batch_mutations.max(1);
            #[cfg(feature = "reading")]
            let readings = match &options.readings {
                Some(dictionary) => Some(Arc::new(TextReadingProvider::load(dictionary)?)),
                None => None,
            };
            #[cfg(not(feature = "reading"))]
            let readings = None;
            let engine = if options.indexed {
                Engine::new_indexed(config, expander)
            } else {
                Engine::new(config, expander)
            }
            .map_err(|error| format!("cannot start search engine: {error}"))?;
            give(
                out,
                KasaneEngine {
                    engine,
                    max_batch,
                    readings,
                },
                "engine",
            )
        })
    }
}

/// Shuts the engine down (bounded wait) and frees it. Free its sources,
/// subscriptions and snapshots too; they keep no thread of their own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_free(engine: *mut KasaneEngine) {
    // SAFETY: forwarded from the caller.
    unsafe { free(engine) };
}

/// `kasane_engine_set_query()` flag: keep spaces in the term instead of
/// splitting it into AND terms.
pub const KASANE_QUERY_SINGLE_TERM: u32 = 1;
/// `kasane_engine_set_query()` flag: highlight every non-overlapping
/// occurrence of each term in the text its best match is in (its kana
/// reading included), like the `g` flag of a regular expression: `kensa` in
/// 検索と検索とけんさく highlights all three. Without it only the best match
/// of a term is highlighted, which is cheaper; ranking and results are the
/// same either way.
pub const KASANE_QUERY_ALL_OCCURRENCES: u32 = 2;

/// Sets the query and waits until it is compiled and its first snapshot is
/// published; earlier queries are superseded (their search work stops).
/// FLAGS is a bitwise OR of `KASANE_QUERY_*` (0 for none). *OUT_REVISION
/// (may be NULL) is the query revision of the snapshots that answer it.
/// Returns `KASANE_SUPERSEDED` (and leaves *OUT_REVISION unset) when a newer
/// query replaced this one first, and `KASANE_TOO_MANY_EXPANSIONS` when a
/// term expands to more readings than the engine takes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_set_query(
    engine: *const KasaneEngine,
    query: *const u8,
    query_len: usize,
    flags: u32,
    out_revision: *mut u64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let engine = &handle(engine, "engine")?.engine;
            let query = text(query, query_len, "query")?.to_owned();
            let known = KASANE_QUERY_SINGLE_TERM | KASANE_QUERY_ALL_OCCURRENCES;
            if flags & !known != 0 {
                return Err(format!("unknown query flags {:#x}", flags & !known));
            }
            let options = QueryOptions::default()
                .single_term(flags & KASANE_QUERY_SINGLE_TERM != 0)
                .all_occurrences(flags & KASANE_QUERY_ALL_OCCURRENCES != 0);
            match engine.set_query_with(query, options) {
                Ok(revision) => {
                    write_out(out_revision, revision.get());
                    Ok(KASANE_OK)
                }
                Err(
                    EngineError::Compile(CompileError::Cancelled)
                    | EngineError::StaleQueryRevision { .. },
                ) => Ok(KASANE_SUPERSEDED),
                Err(EngineError::Compile(CompileError::Expansions { .. })) => {
                    Ok(KASANE_TOO_MANY_EXPANSIONS)
                }
                Err(error) => Err(error.to_string()),
            }
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_set_result_limit(
    engine: *const KasaneEngine,
    limit: u32,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let engine = &handle(engine, "engine")?.engine;
            engine
                .set_result_limit(non_zero(limit, "result limit")?)
                .map_err(|error| error.to_string())?;
            Ok(KASANE_OK)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_latest_snapshot(
    engine: *const KasaneEngine,
    out: *mut *mut KasaneSnapshot,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let engine = &handle(engine, "engine")?.engine;
            let snapshot = engine.latest_snapshot().map_err(|e| e.to_string())?;
            give(out, KasaneSnapshot(snapshot), "snapshot")
        })
    }
}

// ---------------------------------------------------------------------------
// Sources and batches

pub struct KasaneSource {
    source: Source,
    max_batch: usize,
    readings: Readings,
}

/// Creates a source named ID. Items live in named sources; an item is
/// identified by (source, key).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_create_source(
    engine: *const KasaneEngine,
    id: *const u8,
    id_len: usize,
    out: *mut *mut KasaneSource,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let engine = handle(engine, "engine")?;
            let id = text(id, id_len, "source id")?;
            let source = engine.engine.create_source(id).map_err(|e| e.to_string())?;
            give(
                out,
                KasaneSource {
                    source,
                    max_batch: engine.max_batch,
                    readings: engine.readings.clone(),
                },
                "source",
            )
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_source_free(source: *mut KasaneSource) {
    // SAFETY: forwarded from the caller.
    unsafe { free(source) };
}

/// STATE is `KASANE_SOURCE_*`; MESSAGE is used with `KASANE_SOURCE_FAILED`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_source_set_state(
    source: *const KasaneSource,
    state: u32,
    message: *const u8,
    message_len: usize,
    out_store_revision: *mut u64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let source = &handle(source, "source")?.source;
            let state = match state {
                KASANE_SOURCE_LOADING => SourceState::Loading,
                KASANE_SOURCE_READY => SourceState::Ready,
                KASANE_SOURCE_FAILED => {
                    SourceState::Failed(text(message, message_len, "message")?.to_owned())
                }
                other => return Err(format!("unknown source state {other}")),
            };
            let revision = source.set_state(state).map_err(|e| e.to_string())?;
            write_out(out_store_revision, revision.get());
            Ok(KASANE_OK)
        })
    }
}

struct PendingItem {
    key: OsString,
    fields: Vec<(String, Vec<String>)>,
    rank_hint: i64,
}

enum PendingMutation {
    Upsert(PendingItem),
    Remove(OsString),
}

#[derive(Default)]
pub struct KasaneBatch {
    mutations: Vec<PendingMutation>,
}

impl KasaneBatch {
    fn take_batches(&mut self, chunk: usize, readings: &Readings) -> Vec<Batch> {
        let mutations = std::mem::take(&mut self.mutations);
        let mut batches = Vec::with_capacity(mutations.len().div_ceil(chunk));
        let mut current = Batch::new();
        let mut count = 0;
        for mutation in mutations {
            current = match mutation {
                PendingMutation::Upsert(pending) => {
                    let mut item = Item::new(pending.key).rank_hint(pending.rank_hint);
                    for (field, values) in &pending.fields {
                        item = item.field_values(field.as_str(), values.iter().cloned());
                    }
                    current.upsert(with_readings(item, &pending.fields, readings))
                }
                PendingMutation::Remove(key) => current.remove(key),
            };
            count += 1;
            if count == chunk {
                batches.push(std::mem::take(&mut current));
                count = 0;
            }
        }
        if count > 0 {
            batches.push(current);
        }
        batches
    }
}

/// Creates an empty batch, a list of changes: `kasane_batch_upsert()` starts
/// an item (replacing one of the same key), `kasane_batch_field()` and
/// `kasane_batch_rank_hint()` fill the item started last. Repeating a field
/// adds another value to it.
#[unsafe(no_mangle)]
pub extern "C" fn kasane_batch_new() -> *mut KasaneBatch {
    Box::into_raw(Box::default())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_free(batch: *mut KasaneBatch) {
    // SAFETY: forwarded from the caller.
    unsafe { free(batch) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_len(batch: *const KasaneBatch) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe { batch.as_ref() }.map_or(0, |b| b.mutations.len())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_clear(batch: *mut KasaneBatch) {
    // SAFETY: forwarded from the caller.
    if let Some(batch) = unsafe { batch.as_mut() } {
        batch.mutations.clear();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_upsert(
    batch: *mut KasaneBatch,
    key: *const u8,
    key_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let batch = handle_mut(batch, "batch")?;
            let key = bytes(key, key_len, "key")?;
            batch.mutations.push(PendingMutation::Upsert(PendingItem {
                key: OsString::from_vec(key.to_vec()),
                fields: Vec::new(),
                rank_hint: 0,
            }));
            Ok(KASANE_OK)
        })
    }
}

fn last_item(batch: &mut KasaneBatch) -> Result<&mut PendingItem, String> {
    match batch.mutations.last_mut() {
        Some(PendingMutation::Upsert(item)) => Ok(item),
        _ => Err("no item: call kasane_batch_upsert first".to_owned()),
    }
}

/// Adds VALUE to FIELD of the item last started by `kasane_batch_upsert`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_field(
    batch: *mut KasaneBatch,
    field: *const u8,
    field_len: usize,
    value: *const u8,
    value_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let item = last_item(handle_mut(batch, "batch")?)?;
            let field = text(field, field_len, "field")?;
            let value = text(value, value_len, "value")?.to_owned();
            match item.fields.iter_mut().find(|(id, _)| id == field) {
                Some((_, values)) => values.push(value),
                None => item.fields.push((field.to_owned(), vec![value])),
            }
            Ok(KASANE_OK)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_rank_hint(
    batch: *mut KasaneBatch,
    rank_hint: i64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            last_item(handle_mut(batch, "batch")?)?.rank_hint = rank_hint;
            Ok(KASANE_OK)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_batch_remove(
    batch: *mut KasaneBatch,
    key: *const u8,
    key_len: usize,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let batch = handle_mut(batch, "batch")?;
            let key = bytes(key, key_len, "key")?;
            batch
                .mutations
                .push(PendingMutation::Remove(OsString::from_vec(key.to_vec())));
            Ok(KASANE_OK)
        })
    }
}

/// Applies BATCH and empties it (it can be filled again). A batch larger
/// than the engine's limit (4096 changes) is applied in several steps that
/// searches can see one by one; an atomic replace publishes all at once.
/// *OUT_STORE_REVISION is 0 for an empty batch.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_source_apply(
    source: *const KasaneSource,
    batch: *mut KasaneBatch,
    out_store_revision: *mut u64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let source = handle(source, "source")?;
            let batch = handle_mut(batch, "batch")?;
            let mut revision = 0;
            for chunk in batch.take_batches(source.max_batch, &source.readings) {
                revision = source
                    .source
                    .apply_batch(chunk)
                    .map_err(|e| e.to_string())?
                    .store_revision
                    .get();
            }
            write_out(out_store_revision, revision);
            Ok(KASANE_OK)
        })
    }
}

/// The kana readings of the item's field values. A value the analyzer cannot
/// read stays searchable as written, so a failure here is not an error.
#[cfg(feature = "reading")]
fn with_readings(mut item: Item, fields: &[(String, Vec<String>)], readings: &Readings) -> Item {
    // The store admits at most this many derived representations per item.
    const MAX_READINGS: usize = 16;
    let Some(provider) = readings else {
        return item;
    };
    let mut count = 0;
    for (field, values) in fields {
        let field = FieldId::new(field.as_str());
        for (index, value) in values.iter().enumerate() {
            let Ok(representations) =
                provider.representations(CandidateText::new(&field, index, value))
            else {
                continue;
            };
            for representation in representations {
                if count == MAX_READINGS {
                    return item;
                }
                item = item.representation(representation);
                count += 1;
            }
        }
    }
    item
}

#[cfg(not(feature = "reading"))]
fn with_readings(item: Item, _: &[(String, Vec<String>)], _: &Readings) -> Item {
    item
}

// ---------------------------------------------------------------------------
// Replace

pub struct KasaneReplace {
    session: Option<ReplaceSession>,
    max_batch: usize,
    readings: Readings,
}

/// Begins replacing the whole content of SOURCE: the items given between
/// begin and commit stay, the others are removed at commit. MODE is
/// `KASANE_REPLACE_*`: live shows the changes as they come, atomic only at
/// commit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_source_begin_replace(
    source: *const KasaneSource,
    mode: u32,
    out: *mut *mut KasaneReplace,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let source = handle(source, "source")?;
            let mode = match mode {
                KASANE_REPLACE_LIVE => ReplaceMode::Live,
                KASANE_REPLACE_ATOMIC => ReplaceMode::Atomic,
                other => return Err(format!("unknown replace mode {other}")),
            };
            let session = source
                .source
                .begin_replace(mode)
                .map_err(|e| e.to_string())?;
            give(
                out,
                KasaneReplace {
                    session: Some(session),
                    max_batch: source.max_batch,
                    readings: source.readings.clone(),
                },
                "replace",
            )
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_replace_apply(
    replace: *mut KasaneReplace,
    batch: *mut KasaneBatch,
    out_store_revision: *mut u64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let replace = handle_mut(replace, "replace")?;
            let batch = handle_mut(batch, "batch")?;
            let session = replace
                .session
                .as_ref()
                .ok_or("replace is already finished")?;
            let mut revision = 0;
            for chunk in batch.take_batches(replace.max_batch, &replace.readings) {
                revision = session
                    .apply_batch(chunk)
                    .map_err(|e| e.to_string())?
                    .store_revision
                    .get();
            }
            write_out(out_store_revision, revision);
            Ok(KASANE_OK)
        })
    }
}

/// Commits REPLACE: items not given since it began are removed. REPLACE
/// stays a handle to free with `kasane_replace_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_replace_commit(
    replace: *mut KasaneReplace,
    out_store_revision: *mut u64,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let replace = handle_mut(replace, "replace")?;
            let session = replace
                .session
                .take()
                .ok_or("replace is already finished")?;
            let ack = session.commit().map_err(|e| e.to_string())?;
            write_out(out_store_revision, ack.store_revision.get());
            Ok(KASANE_OK)
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_replace_abort(
    replace: *mut KasaneReplace,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let replace = handle_mut(replace, "replace")?;
            if let Some(session) = replace.session.take() {
                session.abort().map_err(|e| e.to_string())?;
            }
            Ok(KASANE_OK)
        })
    }
}

/// Frees REPLACE, aborting it when it was neither committed nor aborted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_replace_free(replace: *mut KasaneReplace) {
    if replace.is_null() {
        return;
    }
    // SAFETY: made by `give` in this crate and freed once.
    let mut replace = unsafe { Box::from_raw(replace) };
    if let Some(session) = replace.session.take() {
        let _ = catch_unwind(AssertUnwindSafe(|| session.abort()));
    }
}

// ---------------------------------------------------------------------------
// Subscriptions and snapshots

pub struct KasaneSubscription(Subscription);

pub struct KasaneSnapshot(Snapshot);

/// Subscribes to the snapshots that ENGINE publishes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_engine_subscribe(
    engine: *const KasaneEngine,
    out: *mut *mut KasaneSubscription,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let engine = &handle(engine, "engine")?.engine;
            let subscription = engine.subscribe().map_err(|e| e.to_string())?;
            give(out, KasaneSubscription(subscription), "subscription")
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_subscription_free(subscription: *mut KasaneSubscription) {
    // SAFETY: forwarded from the caller.
    unsafe { free(subscription) };
}

/// Waits up to TIMEOUT_MS for a snapshot newer than the last one this
/// subscription saw: `KASANE_OK` with *OUT set, or `KASANE_TIMEOUT`.
/// Notifications coalesce, so a snapshot can be skipped; the newest is given.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_subscription_recv(
    subscription: *const KasaneSubscription,
    timeout_ms: u32,
    out: *mut *mut KasaneSnapshot,
    err: *mut *mut c_char,
) -> i32 {
    // SAFETY: forwarded from the caller.
    unsafe {
        guard(err, || {
            let subscription = &handle(subscription, "subscription")?.0;
            match subscription
                .recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
                .map_err(|e| e.to_string())?
            {
                Some(snapshot) => give(out, KasaneSnapshot(snapshot), "snapshot"),
                None => Ok(KASANE_TIMEOUT),
            }
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_snapshot_free(snapshot: *mut KasaneSnapshot) {
    // SAFETY: forwarded from the caller.
    unsafe { free(snapshot) };
}

#[repr(C)]
pub struct KasaneSnapshotInfo {
    pub query_revision: u64,
    pub store_revision: u64,
    pub sequence: u64,
    pub known_items: u64,
    pub evaluated_items: u64,
    pub matched_items: u64,
    /// Candidates still to evaluate; 0 when complete.
    pub remaining: u64,
    pub result_count: u64,
    /// The ranking is final for this query and store revision.
    pub complete: bool,
}

/// Copies the counters of SNAPSHOT to *OUT. Returns false for a NULL
/// argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_snapshot_info(
    snapshot: *const KasaneSnapshot,
    out: *mut KasaneSnapshotInfo,
) -> bool {
    // SAFETY: forwarded from the caller.
    let (Some(snapshot), false) = (unsafe { snapshot.as_ref() }, out.is_null()) else {
        return false;
    };
    let s = &snapshot.0;
    let (complete, remaining) = match s.coverage() {
        Coverage::Complete => (true, 0),
        Coverage::Partial { remaining } => (false, remaining),
    };
    let info = KasaneSnapshotInfo {
        query_revision: s.query_revision().get(),
        store_revision: s.store_revision().get(),
        sequence: s.sequence().get(),
        known_items: s.known_items() as u64,
        evaluated_items: s.evaluated_items() as u64,
        matched_items: s.matched_items() as u64,
        remaining: remaining as u64,
        result_count: s.results().len() as u64,
        complete,
    };
    // SAFETY: OUT is non-null (checked above) and writable.
    unsafe { out.write(info) };
    true
}

#[repr(C)]
pub struct KasaneResult {
    pub source: *const u8,
    pub source_len: usize,
    pub key: *const u8,
    pub key_len: usize,
    pub item_revision: u64,
    pub rank_hint: i64,
    /// Lower is better, within a tier.
    pub cost: u32,
    /// 0 original exact .. 7 general; see `RankTier`.
    pub tier: u8,
    pub highlight_count: usize,
}

/// Copies result INDEX to *OUT. Returns false for a NULL argument or an
/// index out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_snapshot_result(
    snapshot: *const KasaneSnapshot,
    index: usize,
    out: *mut KasaneResult,
) -> bool {
    // SAFETY: forwarded from the caller.
    let (Some(snapshot), false) = (unsafe { snapshot.as_ref() }, out.is_null()) else {
        return false;
    };
    let Some(result) = snapshot.0.results().get(index) else {
        return false;
    };
    let id = result.item_id();
    let source = id.source().as_str();
    let key = id.key().as_bytes();
    let score = result.score();
    let value = KasaneResult {
        source: source.as_ptr(),
        source_len: source.len(),
        key: key.as_ptr(),
        key_len: key.len(),
        item_revision: result.item_revision().get(),
        rank_hint: result.rank_hint(),
        cost: score.cost(),
        tier: score.tier().get(),
        highlight_count: result.highlights().len(),
    };
    // SAFETY: OUT is non-null (checked above) and writable.
    unsafe { out.write(value) };
    true
}

#[repr(C)]
pub struct KasaneHighlight {
    pub field: *const u8,
    pub field_len: usize,
    pub value_index: usize,
    /// Byte offsets into that field value (UTF-8), END exclusive.
    pub start: usize,
    pub end: usize,
}

/// Copies highlight INDEX of result RESULT to *OUT. Returns false for a
/// NULL argument or an index out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_snapshot_highlight(
    snapshot: *const KasaneSnapshot,
    result: usize,
    index: usize,
    out: *mut KasaneHighlight,
) -> bool {
    // SAFETY: forwarded from the caller.
    let (Some(snapshot), false) = (unsafe { snapshot.as_ref() }, out.is_null()) else {
        return false;
    };
    let Some(highlight) = snapshot
        .0
        .results()
        .get(result)
        .and_then(|r| r.highlights().get(index))
    else {
        return false;
    };
    let field = highlight.field_id().as_str();
    let range = highlight.byte_range();
    let value = KasaneHighlight {
        field: field.as_ptr(),
        field_len: field.len(),
        value_index: highlight.value_index(),
        start: range.start,
        end: range.end,
    };
    // SAFETY: OUT is non-null (checked above) and writable.
    unsafe { out.write(value) };
    true
}

/// The text of value VALUE_INDEX of FIELD of result RESULT, as indexed.
/// Returns false for a NULL argument or an index out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kasane_snapshot_field_value(
    snapshot: *const KasaneSnapshot,
    result: usize,
    field: *const u8,
    field_len: usize,
    value_index: usize,
    out: *mut *const u8,
    out_len: *mut usize,
) -> bool {
    // SAFETY: forwarded from the caller.
    let Some(snapshot) = (unsafe { snapshot.as_ref() }) else {
        return false;
    };
    if out.is_null() || out_len.is_null() {
        return false;
    }
    // SAFETY: forwarded from the caller.
    let Ok(field) = (unsafe { text(field, field_len, "field") }) else {
        return false;
    };
    let Some(value) = snapshot
        .0
        .results()
        .get(result)
        .and_then(|r| r.field_value(field, value_index))
    else {
        return false;
    };
    // SAFETY: both checked non-null above and writable.
    unsafe {
        out.write(value.as_ptr());
        out_len.write(value.len());
    }
    true
}
