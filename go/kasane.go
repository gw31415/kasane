// Package kasane links kasane, a Japanese fuzzy search engine written in
// Rust (https://github.com/gw31415/kasane), into a Go program through cgo.
//
// The engine is a prebuilt static library committed in this module
// (lib/<GOOS>_<GOARCH>/libkasane_ffi.a), so `go build` needs a C compiler
// (cgo) but no Rust toolchain. A program that imports this package carries
// the whole engine in its binary: no other process is started.
//
// A search is asynchronous: [Engine.SetQuery] starts it and returns its query
// revision, and snapshots ([Snapshot]) of that revision arrive as candidates
// are evaluated, until one is [Snapshot.Complete]. [Engine.Search] does both
// and waits for the complete snapshot. Setting a newer query supersedes the
// running search.
package kasane

/*
#cgo CFLAGS: -I${SRCDIR}/include
#include "kasane.h"
*/
import "C"

import (
	"context"
	"errors"
	"sync"
	"time"
	"unsafe"
)

const (
	cOK         = 0
	cError      = -1
	cTimeout    = 1
	cSuperseded = 2
	cTooMany    = 3
)

// ErrClosed is returned by a method of a closed Engine, Source or
// Subscription.
var ErrClosed = errors.New("kasane: closed")

// ErrSuperseded is returned by [Engine.SetQuery] and [Engine.Search] when a
// newer query was set before this one was answered.
var ErrSuperseded = errors.New("kasane: query superseded by a newer one")

// ErrTooManyExpansions is returned by [Engine.SetQuery] and [Engine.Search]
// when a term of the query has more readings than the engine expands.
var ErrTooManyExpansions = errors.New("kasane: a term of the query expands to too many readings")

// cstr passes the bytes of S to C without copying; C does not keep them.
func cstr(s string) (*C.uint8_t, C.size_t) {
	if len(s) == 0 {
		return nil, 0
	}
	return (*C.uint8_t)(unsafe.Pointer(unsafe.StringData(s))), C.size_t(len(s))
}

func gostr(p *C.uint8_t, n C.size_t) string {
	if n == 0 {
		return ""
	}
	return C.GoStringN((*C.char)(unsafe.Pointer(p)), C.int(n))
}

func check(code C.int32_t, cerr *C.char) error {
	if code != cError {
		return nil
	}
	if cerr == nil {
		return errors.New("kasane: unknown error")
	}
	msg := C.GoString(cerr)
	C.kasane_string_free(cerr)
	return errors.New("kasane: " + msg)
}

// ABIVersion is the version of the C ABI of the linked library.
func ABIVersion() uint32 { return uint32(C.kasane_abi_version()) }

// Expander says how query terms are read besides their literal text.
type Expander int

const (
	// RomanKana also reads romaji as kana, without a dictionary (default).
	RomanKana Expander = iota
	// Literal matches the literal text only.
	Literal
	// Migemo expands romaji and kana to the words of a Migemo compact
	// dictionary ([Options.Dictionary]).
	Migemo
)

// RomajiOp says how a RomajiRule edits the table (RomajiTableBuilder of
// kasane).
type RomajiOp int

const (
	// RomajiAdd: Key also gives Kana, besides what it gave.
	RomajiAdd RomajiOp = iota
	// RomajiReplace: Key gives Kana only.
	RomajiReplace
	// RomajiRemove: Key gives nothing (Kana is not used).
	RomajiRemove
)

// RomajiRule is an edit of the romaji table: Kana are the readings of Key.
type RomajiRule struct {
	Op   RomajiOp
	Key  string
	Kana []string
}

func (r RomajiRule) apply(p *C.KasaneOptions, step func(C.int32_t) error, cerr **C.char) error {
	k, kn := cstr(r.Key)
	rule := func(op RomajiOp, kana string) error {
		v, vn := cstr(kana)
		return step(C.kasane_options_romaji_rule(p, C.int32_t(op), k, kn, v, vn, cerr))
	}
	if r.Op == RomajiRemove {
		return rule(RomajiRemove, "")
	}
	if len(r.Kana) == 0 {
		return errors.New("kasane: romaji rule " + r.Key + " has no kana")
	}
	if err := rule(r.Op, r.Kana[0]); err != nil {
		return err
	}
	for _, kana := range r.Kana[1:] {
		if err := rule(RomajiAdd, kana); err != nil {
			return err
		}
	}
	return nil
}

// Options configure a new Engine. The zero value is a usable default.
type Options struct {
	Expander Expander
	// Dictionary is the path of the Migemo compact dictionary (Migemo).
	Dictionary string
	// MinMigemoTermChars: shorter terms skip the dictionary (0: 3).
	MinMigemoTermChars int
	// ReadingDictionary turns on kana readings of the items' kanji: the
	// directory of an unpacked lindera-ipadic-*.zip release of Lindera
	// (https://github.com/lindera/lindera/releases). A kana or romaji query
	// then reaches a word by any prefix of its reading ("kensa" reaches 検索)
	// and highlights it whole (扱い for "atukai"), with or without Migemo.
	ReadingDictionary string
	// RomajiRules edit, in order, the table that reads romaji as kana
	// (RomanKana and Migemo), which starts as the standard one. An input
	// method's own table, as skkeleton's, is a RomajiReplace for each rule:
	// {Op: RomajiReplace, Key: "ca", Kana: []string{"か"}}.
	RomajiRules []RomajiRule
	// WorkerCount is the number of search threads (0: one per CPU).
	WorkerCount int
	// ResultLimit is the number of ranked results a snapshot holds (0: 50).
	ResultLimit int
	// NotIndexed turns off evaluating likely candidates first.
	NotIndexed bool
	// FieldCosts adds a ranking cost to matches in a field (lower ranks
	// higher); fields not listed cost DefaultFieldCost.
	FieldCosts       map[string]uint32
	DefaultFieldCost uint32
	// ProtectOriginalExact: a single-term byte-exact match in these fields
	// ranks first.
	ProtectOriginalExact []string
	// RomajiTypo corrects small typos in romaji readings.
	RomajiTypo bool
	// IdentifierTypoFields corrects one typo in long ASCII words in these
	// fields.
	IdentifierTypoFields []string
}

func (o *Options) apply(p *C.KasaneOptions) error {
	var cerr *C.char
	step := func(code C.int32_t) error { return check(code, cerr) }
	switch o.Expander {
	case RomanKana:
	case Literal:
		if err := step(C.kasane_options_use_literal(p, &cerr)); err != nil {
			return err
		}
	case Migemo:
		d, dn := cstr(o.Dictionary)
		if err := step(C.kasane_options_use_migemo(p, d, dn, C.uint32_t(o.MinMigemoTermChars), &cerr)); err != nil {
			return err
		}
	default:
		return errors.New("kasane: unknown expander")
	}
	for _, rule := range o.RomajiRules {
		if err := rule.apply(p, step, &cerr); err != nil {
			return err
		}
	}
	if o.ReadingDictionary != "" {
		d, dn := cstr(o.ReadingDictionary)
		if err := step(C.kasane_options_use_readings(p, d, dn, &cerr)); err != nil {
			return err
		}
	}
	if o.WorkerCount > 0 {
		if err := step(C.kasane_options_set_worker_count(p, C.uint32_t(o.WorkerCount), &cerr)); err != nil {
			return err
		}
	}
	if o.ResultLimit > 0 {
		if err := step(C.kasane_options_set_result_limit(p, C.uint32_t(o.ResultLimit), &cerr)); err != nil {
			return err
		}
	}
	if err := step(C.kasane_options_set_indexed(p, C.bool(!o.NotIndexed), &cerr)); err != nil {
		return err
	}
	for field, cost := range o.FieldCosts {
		f, fn := cstr(field)
		if err := step(C.kasane_options_set_field_cost(p, f, fn, C.uint32_t(cost), &cerr)); err != nil {
			return err
		}
	}
	if err := step(C.kasane_options_set_default_field_cost(p, C.uint32_t(o.DefaultFieldCost), &cerr)); err != nil {
		return err
	}
	for _, field := range o.ProtectOriginalExact {
		f, fn := cstr(field)
		if err := step(C.kasane_options_protect_original_exact(p, f, fn, &cerr)); err != nil {
			return err
		}
	}
	if o.RomajiTypo {
		if err := step(C.kasane_options_enable_romaji_typo(p, &cerr)); err != nil {
			return err
		}
	}
	for _, field := range o.IdentifierTypoFields {
		f, fn := cstr(field)
		if err := step(C.kasane_options_enable_identifier_typo(p, f, fn, &cerr)); err != nil {
			return err
		}
	}
	return nil
}

// Engine is a search engine. Its methods may be called from several
// goroutines at once.
type Engine struct {
	mu  sync.RWMutex
	ptr *C.KasaneEngine
}

// New starts an engine (and loads the Migemo dictionary, if any).
func New(opts Options) (*Engine, error) {
	p := C.kasane_options_new()
	defer C.kasane_options_free(p)
	if err := opts.apply(p); err != nil {
		return nil, err
	}
	e := &Engine{}
	var cerr *C.char
	if err := check(C.kasane_engine_new(p, &e.ptr, &cerr), cerr); err != nil {
		return nil, err
	}
	return e, nil
}

// Close shuts the engine down. Its sources and subscriptions then fail;
// close them too.
func (e *Engine) Close() {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.ptr != nil {
		C.kasane_engine_free(e.ptr)
		e.ptr = nil
	}
}

func (e *Engine) use(f func(*C.KasaneEngine) error) error {
	e.mu.RLock()
	defer e.mu.RUnlock()
	if e.ptr == nil {
		return ErrClosed
	}
	return f(e.ptr)
}

// QueryFlags are per-query options of [Engine.SetQueryWith] and
// [Engine.SearchWith], combined with |.
type QueryFlags uint32

const (
	// SingleTerm keeps spaces in the term instead of splitting AND terms.
	SingleTerm QueryFlags = C.KASANE_QUERY_SINGLE_TERM
	// AllOccurrences highlights every non-overlapping occurrence of each
	// term in the text its best match is in, like the g flag of a regular
	// expression ("kensa" in 検索と検索 highlights both), instead of the best
	// match only. It costs more and changes no result or rank, so a filter
	// that only lists results can leave it off.
	AllOccurrences QueryFlags = C.KASANE_QUERY_ALL_OCCURRENCES
)

// SetQuery sets the query (whitespace separates AND terms) and returns its
// query revision once its first snapshot is published. The search goes on
// in the background; follow it with a Subscription or [Engine.Latest].
func (e *Engine) SetQuery(query string) (uint64, error) {
	return e.SetQueryWith(query, 0)
}

// SetSingleTerm is SetQuery for one term that may contain spaces.
func (e *Engine) SetSingleTerm(query string) (uint64, error) {
	return e.SetQueryWith(query, SingleTerm)
}

// SetQueryWith is SetQuery with per-query FLAGS.
func (e *Engine) SetQueryWith(query string, flags QueryFlags) (uint64, error) {
	var rev C.uint64_t
	err := e.use(func(p *C.KasaneEngine) error {
		q, qn := cstr(query)
		var cerr *C.char
		code := C.kasane_engine_set_query(p, q, qn, C.uint32_t(flags), &rev, &cerr)
		switch code {
		case cSuperseded:
			return ErrSuperseded
		case cTooMany:
			return ErrTooManyExpansions
		}
		return check(code, cerr)
	})
	return uint64(rev), err
}

// SetResultLimit changes how many ranked results the next snapshots hold.
func (e *Engine) SetResultLimit(limit int) error {
	if limit <= 0 {
		return errors.New("kasane: result limit must be greater than zero")
	}
	return e.use(func(p *C.KasaneEngine) error {
		var cerr *C.char
		return check(C.kasane_engine_set_result_limit(p, C.uint32_t(limit), &cerr), cerr)
	})
}

// Latest returns the latest published snapshot.
func (e *Engine) Latest() (*Snapshot, error) {
	var s *Snapshot
	err := e.use(func(p *C.KasaneEngine) error {
		var snap *C.KasaneSnapshot
		var cerr *C.char
		if err := check(C.kasane_engine_latest_snapshot(p, &snap, &cerr), cerr); err != nil {
			return err
		}
		s = takeSnapshot(snap)
		return nil
	})
	return s, err
}

// Search sets QUERY and waits for its complete snapshot. It returns
// ErrSuperseded when another query was set meanwhile, and the error of CTX
// when CTX ends first (the search itself goes on until superseded).
func (e *Engine) Search(ctx context.Context, query string) (*Snapshot, error) {
	return e.SearchWith(ctx, query, 0)
}

// SearchWith is Search with per-query FLAGS.
func (e *Engine) SearchWith(ctx context.Context, query string, flags QueryFlags) (*Snapshot, error) {
	sub, err := e.Subscribe()
	if err != nil {
		return nil, err
	}
	defer sub.Close()
	rev, err := e.SetQueryWith(query, flags)
	if err != nil {
		return nil, err
	}
	snap, err := e.Latest()
	for err == nil {
		switch {
		case snap.QueryRevision > rev:
			return nil, ErrSuperseded
		case snap.QueryRevision == rev && snap.Complete:
			return snap, nil
		}
		snap, err = sub.Next(ctx)
	}
	return nil, err
}

// Subscription delivers the snapshots the engine publishes.
type Subscription struct {
	mu  sync.Mutex
	ptr *C.KasaneSubscription
}

// Subscribe starts a subscription; snapshots published from now on wake it.
func (e *Engine) Subscribe() (*Subscription, error) {
	s := &Subscription{}
	err := e.use(func(p *C.KasaneEngine) error {
		var cerr *C.char
		return check(C.kasane_engine_subscribe(p, &s.ptr, &cerr), cerr)
	})
	if err != nil {
		return nil, err
	}
	return s, nil
}

// pollInterval bounds how long a wait for a snapshot keeps a thread in C
// before CTX is looked at again.
const pollInterval = 20 * time.Millisecond

// Next waits for a snapshot newer than the last one seen. Notifications
// coalesce: the newest snapshot is given, intermediate ones can be skipped.
func (s *Subscription) Next(ctx context.Context) (*Snapshot, error) {
	for {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		snap, err := s.recv(pollInterval)
		if snap != nil || err != nil {
			return snap, err
		}
	}
}

func (s *Subscription) recv(timeout time.Duration) (*Snapshot, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ptr == nil {
		return nil, ErrClosed
	}
	var snap *C.KasaneSnapshot
	var cerr *C.char
	code := C.kasane_subscription_recv(s.ptr, C.uint32_t(timeout/time.Millisecond), &snap, &cerr)
	if err := check(code, cerr); err != nil {
		return nil, err
	}
	if code == cTimeout {
		return nil, nil
	}
	return takeSnapshot(snap), nil
}

// Close ends the subscription.
func (s *Subscription) Close() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ptr != nil {
		C.kasane_subscription_free(s.ptr)
		s.ptr = nil
	}
}

// Tier is the rank tier of a result: a lower tier always ranks higher.
type Tier uint8

const (
	TierOriginalExact Tier = iota
	TierNormalizedExact
	TierReadingExact
	TierAliasExact
	TierWord
	TierPrefix
	TierCorrected
	TierGeneral
)

// Snapshot is the state of a search at one moment, copied out of the engine.
type Snapshot struct {
	QueryRevision uint64
	StoreRevision uint64
	Sequence      uint64
	KnownItems    int
	Evaluated     int
	Matched       int
	// Remaining candidates to evaluate; 0 when Complete.
	Remaining int
	// Complete: the ranking is final for this query and store revision.
	Complete bool
	Results  []Result
}

// Result is one ranked item.
type Result struct {
	Source       string
	Key          string
	ItemRevision uint64
	RankHint     int64
	// Cost orders results within a Tier: lower is better.
	Cost       uint32
	Tier       Tier
	Highlights []Highlight
}

// Highlight is a matched byte range [Start, End) of value ValueIndex of a
// field.
type Highlight struct {
	Field      string
	ValueIndex int
	Start, End int
}

func takeSnapshot(p *C.KasaneSnapshot) *Snapshot {
	defer C.kasane_snapshot_free(p)
	var info C.KasaneSnapshotInfo
	C.kasane_snapshot_info(p, &info)
	s := &Snapshot{
		QueryRevision: uint64(info.query_revision),
		StoreRevision: uint64(info.store_revision),
		Sequence:      uint64(info.sequence),
		KnownItems:    int(info.known_items),
		Evaluated:     int(info.evaluated_items),
		Matched:       int(info.matched_items),
		Remaining:     int(info.remaining),
		Complete:      bool(info.complete),
		Results:       make([]Result, 0, int(info.result_count)),
	}
	fields := map[string]string{}
	field := func(p *C.uint8_t, n C.size_t) string {
		b := unsafe.String((*byte)(unsafe.Pointer(p)), int(n))
		if f, ok := fields[b]; ok {
			return f
		}
		f := gostr(p, n)
		fields[f] = f
		return f
	}
	for i := C.size_t(0); i < C.size_t(info.result_count); i++ {
		var r C.KasaneResult
		if !C.kasane_snapshot_result(p, i, &r) {
			break
		}
		res := Result{
			Source:       field(r.source, r.source_len),
			Key:          gostr(r.key, r.key_len),
			ItemRevision: uint64(r.item_revision),
			RankHint:     int64(r.rank_hint),
			Cost:         uint32(r.cost),
			Tier:         Tier(r.tier),
			Highlights:   make([]Highlight, 0, int(r.highlight_count)),
		}
		for j := C.size_t(0); j < r.highlight_count; j++ {
			var h C.KasaneHighlight
			if !C.kasane_snapshot_highlight(p, i, j, &h) {
				break
			}
			res.Highlights = append(res.Highlights, Highlight{
				Field:      field(h.field, h.field_len),
				ValueIndex: int(h.value_index),
				Start:      int(h.start),
				End:        int(h.end),
			})
		}
		s.Results = append(s.Results, res)
	}
	return s
}
