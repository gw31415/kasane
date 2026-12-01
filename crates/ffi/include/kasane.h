/*
 * kasane.h: C ABI of the kasane search engine (crate kasane-ffi).
 *
 * Link libkasane_ffi.a (and the system libraries its build prints with
 * `cargo rustc -p kasane-ffi --release -- --print native-static-libs`).
 *
 * Conventions
 * - Text goes in as a pointer and a byte length; no NUL is needed and NULL
 *   is accepted for an empty string. Text must be UTF-8, except item keys,
 *   which are bytes.
 * - A function that can fail returns KASANE_OK (or KASANE_TIMEOUT or
 *   KASANE_SUPERSEDED where documented) or
 *   KASANE_ERROR. On KASANE_ERROR, when ERR is not NULL, *ERR is set to a
 *   message that the caller frees with kasane_string_free(); otherwise *ERR
 *   is set to NULL.
 * - Every handle is released by its *_free function, once. Freeing NULL is
 *   allowed.
 * - Engine, source and subscription handles may be used from several threads
 *   at once. Options, batch and replace handles must not.
 * - Pointers read out of a snapshot (kasane_snapshot_result(),
 *   kasane_snapshot_highlight(), kasane_snapshot_field_value()) stay valid
 *   until that snapshot is freed.
 * - Unix only: item keys are OsStr bytes.
 */
#ifndef KASANE_H
#define KASANE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define KASANE_OK 0
#define KASANE_ERROR (-1)
#define KASANE_TIMEOUT 1
#define KASANE_SUPERSEDED 2

/* Bumped whenever a function or a struct here changes. */
#define KASANE_ABI_VERSION 1u

#define KASANE_SOURCE_LOADING 0u
#define KASANE_SOURCE_READY 1u
#define KASANE_SOURCE_FAILED 2u

#define KASANE_REPLACE_LIVE 0u
#define KASANE_REPLACE_ATOMIC 1u

typedef struct KasaneOptions KasaneOptions;
typedef struct KasaneEngine KasaneEngine;
typedef struct KasaneSource KasaneSource;
typedef struct KasaneBatch KasaneBatch;
typedef struct KasaneReplace KasaneReplace;
typedef struct KasaneSubscription KasaneSubscription;
typedef struct KasaneSnapshot KasaneSnapshot;

uint32_t kasane_abi_version(void);
void kasane_string_free(char *s);

/* ---- Options ----------------------------------------------------------
 * Defaults: indexed engine, romaji-to-kana expansion without a dictionary,
 * 50 results, one search worker per CPU, kasane's default search profile. */
KasaneOptions *kasane_options_new(void);
void kasane_options_free(KasaneOptions *options);
int32_t kasane_options_set_worker_count(KasaneOptions *options, uint32_t count, char **err);
int32_t kasane_options_set_result_limit(KasaneOptions *options, uint32_t limit, char **err);
/* An indexed engine evaluates likely candidates first, then completes the
 * same full scan. */
int32_t kasane_options_set_indexed(KasaneOptions *options, bool indexed, char **err);
/* The original text only: no romaji or dictionary expansion. */
int32_t kasane_options_use_literal(KasaneOptions *options, char **err);
/* Romaji is also read as kana (the default). */
int32_t kasane_options_use_roman_kana(KasaneOptions *options, char **err);
/* Migemo with the compact dictionary at DICTIONARY (loaded by
 * kasane_engine_new()). Terms of fewer than MIN_TERM_CHARS Unicode scalars
 * skip the dictionary; 0 means 3. */
int32_t kasane_options_use_migemo(KasaneOptions *options, const uint8_t *dictionary,
                                  size_t dictionary_len, uint32_t min_term_chars, char **err);
/* Ranking cost added to a match in FIELD (lower ranks higher). */
int32_t kasane_options_set_field_cost(KasaneOptions *options, const uint8_t *field,
                                      size_t field_len, uint32_t cost, char **err);
/* Cost of fields without kasane_options_set_field_cost(). */
int32_t kasane_options_set_default_field_cost(KasaneOptions *options, uint32_t cost, char **err);
/* A single-term byte-exact match in FIELD ranks first. */
int32_t kasane_options_protect_original_exact(KasaneOptions *options, const uint8_t *field,
                                              size_t field_len, char **err);
/* Bounded typo correction of romaji readings. */
int32_t kasane_options_enable_romaji_typo(KasaneOptions *options, char **err);
/* One-edit typo correction of long ASCII identifiers in FIELD. */
int32_t kasane_options_enable_identifier_typo(KasaneOptions *options, const uint8_t *field,
                                              size_t field_len, char **err);

/* ---- Engine -------------------------------------------------------------
 * OPTIONS may be NULL for the defaults; it is not taken over. */
int32_t kasane_engine_new(const KasaneOptions *options, KasaneEngine **out, char **err);
/* Shuts the engine down (bounded wait) and frees it. Free its sources,
 * subscriptions and snapshots too; they keep no thread of their own. */
void kasane_engine_free(KasaneEngine *engine);

/* Sets the query and waits until it is compiled and its first snapshot is
 * published; earlier queries are superseded (their search work stops).
 * SINGLE_TERM keeps spaces in the term instead of splitting it into AND
 * terms. *OUT_REVISION (may be NULL) is the query revision of the
 * snapshots that answer it. Returns KASANE_SUPERSEDED (and leaves
 * *OUT_REVISION unset) when a newer query replaced this one first. */
int32_t kasane_engine_set_query(const KasaneEngine *engine, const uint8_t *query,
                                size_t query_len, bool single_term, uint64_t *out_revision,
                                char **err);
int32_t kasane_engine_set_result_limit(const KasaneEngine *engine, uint32_t limit, char **err);
int32_t kasane_engine_latest_snapshot(const KasaneEngine *engine, KasaneSnapshot **out,
                                      char **err);

/* ---- Sources --------------------------------------------------------------
 * Items live in named sources; an item is identified by (source, key). */
int32_t kasane_engine_create_source(const KasaneEngine *engine, const uint8_t *id,
                                    size_t id_len, KasaneSource **out, char **err);
void kasane_source_free(KasaneSource *source);
/* STATE is KASANE_SOURCE_*; MESSAGE is used with KASANE_SOURCE_FAILED. */
int32_t kasane_source_set_state(const KasaneSource *source, uint32_t state,
                                const uint8_t *message, size_t message_len,
                                uint64_t *out_store_revision, char **err);

/* ---- Batches --------------------------------------------------------------
 * A list of changes: kasane_batch_upsert() starts an item (replacing one of
 * the same key), kasane_batch_field() and kasane_batch_rank_hint() fill the
 * item started last. Repeating a field adds another value to it. */
KasaneBatch *kasane_batch_new(void);
void kasane_batch_free(KasaneBatch *batch);
size_t kasane_batch_len(const KasaneBatch *batch);
void kasane_batch_clear(KasaneBatch *batch);
int32_t kasane_batch_upsert(KasaneBatch *batch, const uint8_t *key, size_t key_len, char **err);
int32_t kasane_batch_field(KasaneBatch *batch, const uint8_t *field, size_t field_len,
                           const uint8_t *value, size_t value_len, char **err);
int32_t kasane_batch_rank_hint(KasaneBatch *batch, int64_t rank_hint, char **err);
int32_t kasane_batch_remove(KasaneBatch *batch, const uint8_t *key, size_t key_len, char **err);

/* Applies BATCH and empties it (it can be filled again). A batch larger
 * than the engine's limit (4096 changes) is applied in several steps that
 * searches can see one by one; an atomic replace publishes all at once.
 * *OUT_STORE_REVISION is 0 for an empty batch. */
int32_t kasane_source_apply(const KasaneSource *source, KasaneBatch *batch,
                            uint64_t *out_store_revision, char **err);

/* ---- Replace --------------------------------------------------------------
 * Replaces the whole content of a source: the items given between begin and
 * commit stay, the others are removed at commit. MODE is KASANE_REPLACE_*:
 * live shows the changes as they come, atomic only at commit. */
int32_t kasane_source_begin_replace(const KasaneSource *source, uint32_t mode,
                                    KasaneReplace **out, char **err);
int32_t kasane_replace_apply(KasaneReplace *replace, KasaneBatch *batch,
                             uint64_t *out_store_revision, char **err);
int32_t kasane_replace_commit(KasaneReplace *replace, uint64_t *out_store_revision, char **err);
int32_t kasane_replace_abort(KasaneReplace *replace, char **err);
/* Aborts the replace if it was neither committed nor aborted. */
void kasane_replace_free(KasaneReplace *replace);

/* ---- Snapshots --------------------------------------------------------- */
int32_t kasane_engine_subscribe(const KasaneEngine *engine, KasaneSubscription **out,
                                char **err);
void kasane_subscription_free(KasaneSubscription *subscription);
/* Waits up to TIMEOUT_MS for a newer snapshot: KASANE_OK with *OUT set, or
 * KASANE_TIMEOUT. Notifications coalesce; the newest snapshot is given. */
int32_t kasane_subscription_recv(const KasaneSubscription *subscription, uint32_t timeout_ms,
                                 KasaneSnapshot **out, char **err);
void kasane_snapshot_free(KasaneSnapshot *snapshot);

typedef struct KasaneSnapshotInfo {
    uint64_t query_revision;
    uint64_t store_revision;
    uint64_t sequence;
    uint64_t known_items;
    uint64_t evaluated_items;
    uint64_t matched_items;
    uint64_t remaining; /* candidates still to evaluate; 0 when complete */
    uint64_t result_count;
    bool complete; /* the ranking is final for this query and store revision */
} KasaneSnapshotInfo;

typedef struct KasaneResult {
    const uint8_t *source;
    size_t source_len;
    const uint8_t *key;
    size_t key_len;
    uint64_t item_revision;
    int64_t rank_hint;
    uint32_t cost; /* lower is better, within a tier */
    uint8_t tier;  /* 0 original exact ... 7 general */
    size_t highlight_count;
} KasaneResult;

typedef struct KasaneHighlight {
    const uint8_t *field;
    size_t field_len;
    size_t value_index;
    size_t start; /* byte offsets into that field value, END exclusive */
    size_t end;
} KasaneHighlight;

/* These return false for a NULL argument or an index out of range. */
bool kasane_snapshot_info(const KasaneSnapshot *snapshot, KasaneSnapshotInfo *out);
bool kasane_snapshot_result(const KasaneSnapshot *snapshot, size_t index, KasaneResult *out);
bool kasane_snapshot_highlight(const KasaneSnapshot *snapshot, size_t result, size_t index,
                               KasaneHighlight *out);
bool kasane_snapshot_field_value(const KasaneSnapshot *snapshot, size_t result,
                                 const uint8_t *field, size_t field_len, size_t value_index,
                                 const uint8_t **out, size_t *out_len);

#ifdef __cplusplus
}
#endif

#endif /* KASANE_H */
