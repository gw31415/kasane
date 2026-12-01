package kasane

/*
#include "kasane.h"
*/
import "C"

import (
	"errors"
	"sync"
)

// Item is a searchable entry. Key identifies it within its Source; its
// fields hold the text searched (a field may have several values).
type Item struct {
	Key      string
	Fields   []Field
	RankHint int64
}

// Field is a named list of values of an Item.
type Field struct {
	Name   string
	Values []string
}

// Text is a Field with the given values.
func Text(name string, values ...string) Field { return Field{Name: name, Values: values} }

// SourceState is the loading state of a Source, shown in snapshots.
type SourceState uint32

const (
	SourceLoading SourceState = iota
	SourceReady
	SourceFailed
)

// ReplaceMode says when the changes of [Source.Replace] become searchable.
type ReplaceMode uint32

const (
	// ReplaceLive shows the changes as they are given.
	ReplaceLive ReplaceMode = iota
	// ReplaceAtomic shows them all at once when the replace is committed.
	ReplaceAtomic
)

// Source is a named set of items in an Engine. Its methods may be called
// from several goroutines at once.
type Source struct {
	mu  sync.RWMutex
	ptr *C.KasaneSource
}

// Source creates the source ID (once per engine).
func (e *Engine) Source(id string) (*Source, error) {
	s := &Source{}
	err := e.use(func(p *C.KasaneEngine) error {
		i, in := cstr(id)
		var cerr *C.char
		return check(C.kasane_engine_create_source(p, i, in, &s.ptr, &cerr), cerr)
	})
	if err != nil {
		return nil, err
	}
	return s, nil
}

// Close releases the source handle; its items stay in the engine.
func (s *Source) Close() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ptr != nil {
		C.kasane_source_free(s.ptr)
		s.ptr = nil
	}
}

func (s *Source) use(f func(*C.KasaneSource) error) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.ptr == nil {
		return ErrClosed
	}
	return f(s.ptr)
}

// newBatch builds a C batch of UPSERTS then REMOVES; the caller frees it.
func newBatch(upserts []Item, removes []string) (*C.KasaneBatch, error) {
	b := C.kasane_batch_new()
	var cerr *C.char
	for _, item := range upserts {
		k, kn := cstr(item.Key)
		if err := check(C.kasane_batch_upsert(b, k, kn, &cerr), cerr); err != nil {
			C.kasane_batch_free(b)
			return nil, err
		}
		if item.RankHint != 0 {
			if err := check(C.kasane_batch_rank_hint(b, C.int64_t(item.RankHint), &cerr), cerr); err != nil {
				C.kasane_batch_free(b)
				return nil, err
			}
		}
		for _, field := range item.Fields {
			f, fn := cstr(field.Name)
			for _, value := range field.Values {
				v, vn := cstr(value)
				if err := check(C.kasane_batch_field(b, f, fn, v, vn, &cerr), cerr); err != nil {
					C.kasane_batch_free(b)
					return nil, err
				}
			}
		}
	}
	for _, key := range removes {
		k, kn := cstr(key)
		if err := check(C.kasane_batch_remove(b, k, kn, &cerr), cerr); err != nil {
			C.kasane_batch_free(b)
			return nil, err
		}
	}
	return b, nil
}

// Apply adds or replaces UPSERTS and removes the items of REMOVES, and
// returns the store revision. More than 4096 changes are applied in steps
// that a search can see one by one; [Source.Replace] with ReplaceAtomic
// publishes them at once.
func (s *Source) Apply(upserts []Item, removes []string) (uint64, error) {
	b, err := newBatch(upserts, removes)
	if err != nil {
		return 0, err
	}
	defer C.kasane_batch_free(b)
	var rev C.uint64_t
	err = s.use(func(p *C.KasaneSource) error {
		var cerr *C.char
		return check(C.kasane_source_apply(p, b, &rev, &cerr), cerr)
	})
	return uint64(rev), err
}

// Upsert adds ITEMS, replacing those of the same key.
func (s *Source) Upsert(items ...Item) (uint64, error) { return s.Apply(items, nil) }

// Remove removes the items of KEYS.
func (s *Source) Remove(keys ...string) (uint64, error) { return s.Apply(nil, keys) }

// Replace makes ITEMS the whole content of the source: other items are
// removed.
func (s *Source) Replace(mode ReplaceMode, items []Item) (uint64, error) {
	b, err := newBatch(items, nil)
	if err != nil {
		return 0, err
	}
	defer C.kasane_batch_free(b)
	var rev C.uint64_t
	err = s.use(func(p *C.KasaneSource) error {
		var r *C.KasaneReplace
		var cerr *C.char
		if err := check(C.kasane_source_begin_replace(p, C.uint32_t(mode), &r, &cerr), cerr); err != nil {
			return err
		}
		defer C.kasane_replace_free(r) // aborts unless committed
		if err := check(C.kasane_replace_apply(r, b, &rev, &cerr), cerr); err != nil {
			return err
		}
		return check(C.kasane_replace_commit(r, &rev, &cerr), cerr)
	})
	return uint64(rev), err
}

// SetState sets the loading state of the source; MESSAGE goes with
// SourceFailed.
func (s *Source) SetState(state SourceState, message string) error {
	if state > SourceFailed {
		return errors.New("kasane: unknown source state")
	}
	return s.use(func(p *C.KasaneSource) error {
		m, mn := cstr(message)
		var cerr *C.char
		return check(C.kasane_source_set_state(p, C.uint32_t(state), m, mn, nil, &cerr), cerr)
	})
}
