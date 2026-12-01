package kasane

import (
	"context"
	"errors"
	"os"
	"slices"
	"strconv"
	"sync"
	"testing"
	"time"
)

func newEngine(t *testing.T, opts Options) *Engine {
	t.Helper()
	opts.WorkerCount = 2
	e, err := New(opts)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(e.Close)
	return e
}

func keys(s *Snapshot) []string {
	var out []string
	for _, r := range s.Results {
		out = append(out, r.Key)
	}
	return out
}

func search(t *testing.T, e *Engine, q string) *Snapshot {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	s, err := e.Search(ctx, q)
	if err != nil {
		t.Fatalf("search %q: %v", q, err)
	}
	return s
}

func TestSearch(t *testing.T) {
	if v := ABIVersion(); v != 2 {
		t.Fatalf("ABI version %d", v)
	}
	e := newEngine(t, Options{})
	src, err := e.Source("words")
	if err != nil {
		t.Fatal(err)
	}
	defer src.Close()
	if _, err := src.Upsert(
		Item{Key: "1", Fields: []Field{Text("text", "今回の予定")}},
		Item{Key: "2", Fields: []Field{Text("text", "かんたん")}},
		Item{Key: "3", Fields: []Field{Text("text", "document", "other value")}},
	); err != nil {
		t.Fatal(err)
	}

	s := search(t, e, "kantan")
	if len(s.Results) == 0 || s.Results[0].Key != "2" || s.Results[0].Source != "words" {
		t.Fatalf("kantan: %+v", s.Results)
	}
	h := s.Results[0].Highlights
	if len(h) == 0 || h[0] != (Highlight{Field: "text", ValueIndex: 0, Start: 0, End: len("かんたん")}) {
		t.Fatalf("highlights: %+v", h)
	}

	if got := keys(search(t, e, "doc")); !slices.Equal(got, []string{"3"}) {
		t.Fatalf("doc: %v", got)
	}

	if _, err := src.Remove("3"); err != nil {
		t.Fatal(err)
	}
	if got := keys(search(t, e, "doc")); len(got) != 0 {
		t.Fatalf("doc after remove: %v", got)
	}

	if _, err := src.Replace(ReplaceAtomic, []Item{
		{Key: "2", Fields: []Field{Text("text", "かんたん")}},
		{Key: "4", Fields: []Field{Text("text", "kantan mode")}},
	}); err != nil {
		t.Fatal(err)
	}
	got := keys(search(t, e, "kantan"))
	if !slices.Contains(got, "2") || !slices.Contains(got, "4") {
		t.Fatalf("after replace: %v", got)
	}
	if got := keys(search(t, e, "yotei")); len(got) != 0 {
		t.Fatalf("replaced item still found: %v", got)
	}
}

func TestManyItemsAndConcurrentQueries(t *testing.T) {
	e := newEngine(t, Options{Expander: Literal, ResultLimit: 5})
	src, err := e.Source("bulk")
	if err != nil {
		t.Fatal(err)
	}
	defer src.Close()
	items := make([]Item, 10000) // more than one engine batch
	for i := range items {
		items[i] = Item{Key: strconv.Itoa(i), Fields: []Field{Text("t", "item number "+strconv.Itoa(i))}}
	}
	if _, err := src.Upsert(items...); err != nil {
		t.Fatal(err)
	}
	s := search(t, e, "number")
	if s.KnownItems != len(items) || len(s.Results) != 5 {
		t.Fatalf("known %d, results %d", s.KnownItems, len(s.Results))
	}

	// Concurrent searches: each ends complete or superseded, never wrong.
	var wg sync.WaitGroup
	for i := range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			q := []string{"item", "number", "1234", "zzz"}[i%4]
			if _, err := e.Search(ctx, q); err != nil && !errors.Is(err, ErrSuperseded) {
				t.Errorf("%s: %v", q, err)
			}
		}()
	}
	wg.Wait()
}

func TestErrors(t *testing.T) {
	if _, err := New(Options{Expander: Migemo, Dictionary: "/nonexistent/dict"}); err == nil {
		t.Fatal("missing dictionary accepted")
	}
	if _, err := New(Options{ReadingDictionary: "/nonexistent/ipadic"}); err == nil {
		t.Fatal("missing reading dictionary accepted")
	}
	e := newEngine(t, Options{})
	sub, err := e.Subscribe()
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := sub.Next(ctx); !errors.Is(err, context.Canceled) {
		t.Fatalf("next with a cancelled context: %v", err)
	}
	sub.Close()
	if _, err := sub.Next(context.Background()); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed subscription: %v", err)
	}
	e.Close()
	if _, err := e.SetQuery("x"); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed engine: %v", err)
	}
}

// With an IPADIC directory ($GODA_KASANE_IPADIC), every prefix of a word's
// romaji reaches the word, and the highlight covers it whole.
func TestReadings(t *testing.T) {
	dict := os.Getenv("GODA_KASANE_IPADIC")
	if dict == "" {
		t.Skip("GODA_KASANE_IPADIC is not set")
	}
	e := newEngine(t, Options{ReadingDictionary: dict})
	src, err := e.Source("lines")
	if err != nil {
		t.Fatal(err)
	}
	defer src.Close()
	lines := []string{"漢字の検索と日本語の歴史", "扱い", "保存"}
	var items []Item
	for i, line := range lines {
		items = append(items, Item{Key: strconv.Itoa(i), Fields: []Field{Text("text", line)}})
	}
	if _, err := src.Upsert(items...); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct{ query, key, want string }{
		{"kensa", "0", "検索"},
		{"niho", "0", "日本語"},
		{"kan", "0", "漢字"},
		{"atukai", "1", "扱い"},
		{"ho", "2", "保存"},
		{"hozo", "2", "保存"},
	} {
		s := search(t, e, c.query)
		i := slices.IndexFunc(s.Results, func(r Result) bool { return r.Key == c.key })
		if i < 0 {
			t.Errorf("%s: no %s in %v", c.query, c.key, keys(s))
			continue
		}
		line, _ := strconv.Atoi(c.key)
		h := s.Results[i].Highlights
		if len(h) != 1 || lines[line][h[0].Start:h[0].End] != c.want {
			t.Errorf("%s: highlights %+v, want %s", c.query, h, c.want)
		}
	}
}

func TestRomajiRules(t *testing.T) {
	e, err := New(Options{RomajiRules: []RomajiRule{{Op: RomajiReplace, Key: "ca", Kana: []string{"か"}}, {Op: RomajiAdd, Key: "cna", Kana: []string{"きゃ"}}}})
	if err != nil {
		t.Fatal(err)
	}
	defer e.Close()
	src, err := e.Source("s")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := src.Replace(ReplaceAtomic, []Item{{Key: "0", Fields: []Field{Text("text", "かきゃく")}}}); err != nil {
		t.Fatal(err)
	}
	if err := src.SetState(SourceReady, ""); err != nil {
		t.Fatal(err)
	}
	for _, q := range []string{"cacnaku", "kakyaku"} {
		snap, err := e.Search(context.Background(), q)
		if err != nil {
			t.Fatal(err)
		}
		if len(snap.Results) != 1 {
			t.Fatalf("%s: %d results", q, len(snap.Results))
		}
	}
	if _, err := New(Options{RomajiRules: []RomajiRule{{Op: RomajiReplace, Key: "", Kana: []string{"か"}}}}); err == nil {
		t.Fatal("an empty key must fail")
	}
}

// AllOccurrences highlights every occurrence of a term in the line, not only
// the best one.
func TestAllOccurrences(t *testing.T) {
	e := newEngine(t, Options{})
	src, err := e.Source("lines")
	if err != nil {
		t.Fatal(err)
	}
	defer src.Close()
	line := "かんたんな foo かんたんに bar かんたん"
	if _, err := src.Upsert(Item{Key: "1", Fields: []Field{Text("text", line)}}); err != nil {
		t.Fatal(err)
	}
	count := func(flags QueryFlags) int {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		s, err := e.SearchWith(ctx, "kantan", flags)
		if err != nil || len(s.Results) != 1 {
			t.Fatalf("kantan: %v %+v", err, s)
		}
		for _, h := range s.Results[0].Highlights {
			if line[h.Start:h.End] != "かんたん" {
				t.Fatalf("highlight %q", line[h.Start:h.End])
			}
		}
		return len(s.Results[0].Highlights)
	}
	if n := count(0); n != 1 {
		t.Errorf("without AllOccurrences: %d highlights", n)
	}
	if n := count(AllOccurrences); n != 3 {
		t.Errorf("with AllOccurrences: %d highlights", n)
	}
}
