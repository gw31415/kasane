//! Joint alignment of a query DAG with ordered original/reading choices.
//!
//! A candidate reading's provenance divides one original field value into
//! ordered segments. Each segment may use the original surface or its known
//! kana/IME-key representation. Dynamic programming merges paths at every segment boundary,
//! so the candidate's completed spelling combinations are never materialized.

use std::ops::Range;

use crate::align::{AlignError, AlignmentQuality, AlignmentSummary, Cancellation};
use crate::model::AlignmentCosts;
use crate::normalize::{Boundary, PreparedChar, PreparedText};
use crate::query::{Interpretation, QueryGraph};
use crate::representation::OriginSpan;

const BEFORE: usize = 0;
const CONTIGUOUS: usize = 1;
const GAP: usize = 2;
const AFTER: usize = 3;
const MODE_COUNT: usize = 4;
const FLAG_COUNT: usize = 4;
const ORIGINAL_MATCHED: usize = 1;
const READING_MATCHED: usize = 2;
const BOTH_MATCHED: usize = ORIGINAL_MATCHED | READING_MATCHED;
const MAX_ROMAJI_OMITTED_VOWELS: usize = 2;
const INFINITE: u32 = u32::MAX;

#[derive(Debug, Clone)]
pub(crate) struct JointCandidate {
    segments: Box<[JointSegment]>,
}

#[derive(Debug, Clone)]
struct JointSegment {
    // Store-approved values and representations are at most 1 MiB, so these
    // byte/character offsets fit u32 while keeping the per-word graph compact.
    original_chars: Range<u32>,
    reading_chars: Range<u32>,
    source: Range<u32>,
    differs: bool,
}

impl JointCandidate {
    /// Build only from a complete, non-overlapping origin partition of one
    /// original value (or one contiguous long-name window). Ambiguous origin
    /// mappings remain ordinary derived representations.
    pub(crate) fn from_reading(
        original: &PreparedText,
        reading: &PreparedText,
        origins: &[OriginSpan],
    ) -> Option<Self> {
        if origins.len() < 2 {
            return None;
        }
        let first = origins.first()?;
        let source_start = first.source_byte_range().start;
        let mut source_end = source_start;
        let mut reading_end = 0usize;
        let mut segments = Vec::with_capacity(origins.len());
        let mut option_chars = 0usize;
        let mut has_choice = false;
        for origin in origins {
            let source = origin.source_byte_range();
            let derived = origin.representation_byte_range();
            if source.start != source_end
                || derived.start != reading_end
                || source.end > original.original().len()
                || derived.end > reading.original().len()
                || source.start == source.end
                || derived.start == derived.end
                || origin.field_id() != first.field_id()
                || origin.value_index() != first.value_index()
            {
                return None;
            }
            let original_range = char_range(original.chars(), &original.absolute_source(source))?;
            let reading_range = char_range(reading.chars(), &reading.absolute_source(derived))?;
            if original_range.is_empty() || reading_range.is_empty() {
                return None;
            }
            let differs = !original.chars()[original_range.clone()]
                .iter()
                .map(|ch| ch.ch)
                .eq(reading.chars()[reading_range.clone()]
                    .iter()
                    .map(|ch| ch.ch));
            option_chars = option_chars.checked_add(original_range.len())?;
            if differs {
                option_chars = option_chars.checked_add(reading_range.len())?;
                has_choice = true;
            }
            let original_chars = u32::try_from(original_range.start).ok()?
                ..u32::try_from(original_range.end).ok()?;
            let reading_chars =
                u32::try_from(reading_range.start).ok()?..u32::try_from(reading_range.end).ok()?;
            segments.push(JointSegment {
                original_chars,
                reading_chars,
                source: u32::try_from(source.start).ok()?..u32::try_from(source.end).ok()?,
                differs,
            });
            source_end = source.end;
            reading_end = derived.end;
        }
        if !has_choice || option_chars == 0 || reading_end != reading.original().len() {
            return None;
        }
        // The source partition may represent a window within a long name,
        // but every byte in that window must have one ordered source segment.
        if source_end <= source_start {
            return None;
        }
        Some(Self {
            segments: segments.into_boxed_slice(),
        })
    }

    pub(crate) fn retained_capacity_bytes(&self) -> usize {
        self.segments.len() * std::mem::size_of::<JointSegment>()
    }

    fn option_chars(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| {
                (segment.original_chars.end - segment.original_chars.start) as usize
                    + if segment.differs {
                        (segment.reading_chars.end - segment.reading_chars.start) as usize
                    } else {
                        0
                    }
            })
            .sum()
    }
}

fn char_range(chars: &[PreparedChar], bytes: &Range<usize>) -> Option<Range<usize>> {
    let start = chars.partition_point(|ch| ch.source.end() <= bytes.start);
    let end = chars.partition_point(|ch| ch.source.start() < bytes.end);
    if start >= end
        || chars[start..end]
            .iter()
            .any(|ch| ch.source.start() < bytes.start || ch.source.end() > bytes.end)
    {
        None
    } else {
        Some(start..end)
    }
}

#[derive(Debug, Clone, Copy)]
struct Cell<M> {
    cost: u32,
    mark: M,
}

impl<M: Default> Cell<M> {
    fn unreachable() -> Self {
        Self {
            cost: INFINITE,
            mark: M::default(),
        }
    }
}

#[derive(Debug)]
struct Frontier<M> {
    cells: Vec<Cell<M>>,
    active: Vec<usize>,
}

impl<M> Default for Frontier<M> {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            active: Vec::new(),
        }
    }
}

impl<M: Copy + Default> Frontier<M> {
    fn resize_and_clear(&mut self, count: usize) {
        self.clear();
        self.cells.resize(count, Cell::unreachable());
    }

    fn clear(&mut self) {
        for index in self.active.drain(..) {
            self.cells[index] = Cell::unreachable();
        }
    }

    fn update(&mut self, index: usize, cost: u32, mark: M) {
        let cell = &mut self.cells[index];
        if cost < cell.cost {
            if cell.cost == INFINITE {
                self.active.push(index);
            }
            *cell = Cell { cost, mark };
        }
    }

    fn retained_capacity_bytes(&self) -> usize {
        self.cells.capacity() * std::mem::size_of::<Cell<M>>()
            + self.active.capacity() * std::mem::size_of::<usize>()
    }
}

#[derive(Debug)]
struct Scratch<M> {
    boundary: Frontier<M>,
    work: Frontier<M>,
    next: Frontier<M>,
    merged: Frontier<M>,
}

impl<M> Default for Scratch<M> {
    fn default() -> Self {
        Self {
            boundary: Frontier::default(),
            work: Frontier::default(),
            next: Frontier::default(),
            merged: Frontier::default(),
        }
    }
}

impl<M: Copy + Default> Scratch<M> {
    fn reset(&mut self, states: usize, skip_states: usize, root: M) {
        let count = states
            .saturating_mul(MODE_COUNT)
            .saturating_mul(FLAG_COUNT)
            .saturating_mul(skip_states);
        self.boundary.resize_and_clear(count);
        self.work.resize_and_clear(count);
        self.next.resize_and_clear(count);
        self.merged.resize_and_clear(count);
        self.boundary
            .update(index(0, BEFORE, 0, 0, skip_states), 0, root);
    }

    fn retained_capacity_bytes(&self) -> usize {
        self.boundary.retained_capacity_bytes()
            + self.work.retained_capacity_bytes()
            + self.next.retained_capacity_bytes()
            + self.merged.retained_capacity_bytes()
    }
}

#[derive(Debug, Default)]
pub(crate) struct JointScoreScratch {
    inner: Scratch<()>,
}

impl JointScoreScratch {
    pub(crate) fn retained_capacity_bytes(&self) -> usize {
        self.inner.retained_capacity_bytes()
    }
}

trait TracePolicy {
    type Mark: Copy + Default;

    fn root(&mut self) -> Self::Mark;
    fn matched(&mut self, previous: Self::Mark, source: &Range<usize>) -> Self::Mark;
}

#[derive(Default)]
struct ScoreTrace;

impl TracePolicy for ScoreTrace {
    type Mark = ();

    fn root(&mut self) {}

    fn matched(&mut self, _previous: (), _source: &Range<usize>) {}
}

#[derive(Debug, Clone)]
struct TraceNode {
    previous: usize,
    source: Range<usize>,
}

#[derive(Default)]
struct TraceArena {
    nodes: Vec<TraceNode>,
}

impl TraceArena {
    fn ranges(&self, mut mark: usize) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        while mark != 0 {
            let node = &self.nodes[mark - 1];
            ranges.push(node.source.clone());
            mark = node.previous;
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        merged
    }
}

impl TracePolicy for TraceArena {
    type Mark = usize;

    fn root(&mut self) -> usize {
        self.nodes.clear();
        0
    }

    fn matched(&mut self, previous: usize, source: &Range<usize>) -> usize {
        self.nodes.push(TraceNode {
            previous,
            source: source.clone(),
        });
        self.nodes.len()
    }
}

#[derive(Debug, Clone, Copy)]
struct Best<M> {
    cost: u32,
    mark: M,
    interpretation: Interpretation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JointTrace {
    pub summary: AlignmentSummary,
    pub ranges: Vec<Range<usize>>,
}

#[derive(Clone, Copy)]
pub(crate) struct JointAlignmentInput<'a> {
    pub graph: &'a QueryGraph,
    pub candidate: &'a JointCandidate,
    pub original: &'a PreparedText,
    pub reading: &'a PreparedText,
    /// IME-key branches may omit at most two vowels before the query accepts.
    /// Kana branches retain the ordinary candidate-side fuzzy contract.
    pub romaji_key: bool,
    pub costs: AlignmentCosts,
    pub max_cells: usize,
}

pub(crate) fn match_cancellable<C: Cancellation>(
    scratch: &mut JointScoreScratch,
    input: JointAlignmentInput<'_>,
    cancellation: &C,
) -> Result<Option<AlignmentSummary>, AlignError> {
    run(&mut scratch.inner, &mut ScoreTrace, input, cancellation).map(|best| best.map(summary))
}

pub(crate) fn trace_cancellable<C: Cancellation>(
    input: JointAlignmentInput<'_>,
    cancellation: &C,
) -> Result<Option<JointTrace>, AlignError> {
    let mut scratch = Scratch::default();
    let mut trace = TraceArena::default();
    run(&mut scratch, &mut trace, input, cancellation).map(|best| {
        best.map(|best| JointTrace {
            summary: summary(best),
            ranges: trace.ranges(best.mark),
        })
    })
}

fn summary<M>(best: Best<M>) -> AlignmentSummary {
    AlignmentSummary {
        cost: best.cost,
        interpretation: best.interpretation.kind,
        reason: best.interpretation.reason,
        // Both original and reading characters were matched. Their lengths
        // are in different domains, so a single-string exact/prefix label
        // would overstate the quality of this derived route.
        quality: AlignmentQuality::Subsequence,
    }
}

fn run<P: TracePolicy, C: Cancellation>(
    scratch: &mut Scratch<P::Mark>,
    trace: &mut P,
    input: JointAlignmentInput<'_>,
    cancellation: &C,
) -> Result<Option<Best<P::Mark>>, AlignError> {
    let JointAlignmentInput {
        graph,
        candidate,
        original,
        reading,
        romaji_key,
        costs,
        max_cells,
    } = input;
    let skip_states = if romaji_key {
        MAX_ROMAJI_OMITTED_VOWELS + 1
    } else {
        1
    };
    let required = graph
        .states
        .len()
        .saturating_mul(candidate.option_chars())
        .saturating_mul(MODE_COUNT)
        .saturating_mul(FLAG_COUNT)
        .saturating_mul(skip_states);
    if required > max_cells {
        return Err(AlignError::ResourceLimit {
            actual: required,
            limit: max_cells,
        });
    }
    if cancellation.is_cancelled() {
        return Err(AlignError::Cancelled);
    }
    scratch.reset(graph.states.len(), skip_states, trace.root());
    let mut processed = 0usize;
    for segment in &candidate.segments {
        scratch.merged.clear();
        let source_range = segment.source.start as usize..segment.source.end as usize;
        for (chars, reading_option) in [
            (
                &original.chars()
                    [segment.original_chars.start as usize..segment.original_chars.end as usize],
                false,
            ),
            (
                &reading.chars()
                    [segment.reading_chars.start as usize..segment.reading_chars.end as usize],
                true,
            ),
        ] {
            if reading_option && !segment.differs {
                continue;
            }
            scratch.work.clear();
            for &cell_index in &scratch.boundary.active {
                let cell = scratch.boundary.cells[cell_index];
                scratch.work.update(cell_index, cell.cost, cell.mark);
            }
            for ch in chars {
                scratch.next.clear();
                for &cell_index in &scratch.work.active {
                    processed = processed.saturating_add(1);
                    if processed & 4_095 == 0 && cancellation.is_cancelled() {
                        return Err(AlignError::Cancelled);
                    }
                    let (state, mode, flags, skipped_vowels) = decode(cell_index, skip_states);
                    let from = scratch.work.cells[cell_index];
                    let (skip_mode, skip_cost) = match mode {
                        BEFORE => (BEFORE, costs.leading),
                        CONTIGUOUS => (GAP, costs.gap_open.saturating_add(costs.gap_extend)),
                        GAP => (GAP, costs.gap_extend),
                        AFTER => (AFTER, costs.trailing),
                        _ => unreachable!("four candidate alignment modes"),
                    };
                    let skip_allowed = !romaji_key
                        || !reading_option
                        || mode == AFTER
                        || (is_ascii_vowel(ch.ch) && skipped_vowels < MAX_ROMAJI_OMITTED_VOWELS);
                    if skip_allowed {
                        let next_skipped = if romaji_key && reading_option && mode != AFTER {
                            skipped_vowels + 1
                        } else {
                            skipped_vowels
                        };
                        scratch.next.update(
                            index(state, skip_mode, flags, next_skipped, skip_states),
                            add(from.cost, skip_cost),
                            from.mark,
                        );
                    }
                    if mode == AFTER {
                        continue;
                    }
                    for edge in graph.outgoing(state) {
                        if edge.ch != ch.ch {
                            continue;
                        }
                        let bonus = if mode == CONTIGUOUS {
                            0
                        } else {
                            match ch.boundary {
                                Boundary::None => 0,
                                Boundary::Word => costs.boundary_bonus,
                                Boundary::Uppercase => costs
                                    .boundary_bonus
                                    .saturating_add(costs.uppercase_boundary_bonus),
                            }
                        };
                        let matched_cost = from.cost.saturating_sub(bonus);
                        let next_flags = flags
                            | if reading_option {
                                READING_MATCHED
                            } else {
                                ORIGINAL_MATCHED
                            };
                        let local_source;
                        let source = if reading_option {
                            &source_range
                        } else {
                            local_source = original.local_source(ch);
                            &local_source
                        };
                        let mark = trace.matched(from.mark, source);
                        scratch.next.update(
                            index(edge.to, CONTIGUOUS, next_flags, skipped_vowels, skip_states),
                            matched_cost,
                            mark,
                        );
                        if next_flags == BOTH_MATCHED
                            && let Some(interpretation) = graph.states[edge.to].accepting
                        {
                            scratch.next.update(
                                index(edge.to, AFTER, next_flags, skipped_vowels, skip_states),
                                add(matched_cost, interpretation.cost),
                                mark,
                            );
                        }
                    }
                }
                scratch.work.clear();
                std::mem::swap(&mut scratch.work, &mut scratch.next);
            }
            for &cell_index in &scratch.work.active {
                let cell = scratch.work.cells[cell_index];
                scratch.merged.update(cell_index, cell.cost, cell.mark);
            }
            scratch.work.clear();
        }
        scratch.boundary.clear();
        std::mem::swap(&mut scratch.boundary, &mut scratch.merged);
        if scratch.boundary.active.is_empty() {
            return Ok(None);
        }
    }
    let mut best: Option<Best<P::Mark>> = None;
    for &cell_index in &scratch.boundary.active {
        let (state, mode, flags, _) = decode(cell_index, skip_states);
        if mode != AFTER || flags != BOTH_MATCHED {
            continue;
        }
        let Some(interpretation) = graph.states[state].accepting else {
            continue;
        };
        let cell = scratch.boundary.cells[cell_index];
        if best.as_ref().is_none_or(|current| {
            (cell.cost, interpretation.order_key())
                < (current.cost, current.interpretation.order_key())
        }) {
            best = Some(Best {
                cost: cell.cost,
                mark: cell.mark,
                interpretation,
            });
        }
    }
    Ok(best)
}

fn index(state: usize, mode: usize, flags: usize, skipped: usize, skip_states: usize) -> usize {
    ((state * MODE_COUNT + mode) * FLAG_COUNT + flags) * skip_states + skipped
}

fn decode(index: usize, skip_states: usize) -> (usize, usize, usize, usize) {
    let skipped = index % skip_states;
    let index = index / skip_states;
    (
        index / (MODE_COUNT * FLAG_COUNT),
        (index / FLAG_COUNT) % MODE_COUNT,
        index % FLAG_COUNT,
        skipped,
    )
}

fn is_ascii_vowel(ch: char) -> bool {
    matches!(ch.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u')
}

fn add(left: u32, right: u32) -> u32 {
    left.saturating_add(right).min(INFINITE - 1)
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::time::Instant;

    use crate::align::match_cancellable as match_one_string;
    use crate::align::{NeverCancelled, ScoreScratch, score};
    use crate::japanese::RomanKanaExpander;
    use crate::model::{FieldId, Normalization};
    use crate::normalize::prepare;
    use crate::query::{QueryCompiler, TermMatch};

    use super::*;

    fn fixture() -> (PreparedText, PreparedText, JointCandidate) {
        let original = prepare("abcd".to_owned(), Normalization::default());
        let reading = prepare("xyuv".to_owned(), Normalization::default());
        let field = FieldId::new("stem");
        let origins = [
            OriginSpan::new(field.clone(), 0, 0..2, 0..2),
            OriginSpan::new(field, 0, 2..4, 2..4),
        ];
        let joint =
            JointCandidate::from_reading(&original, &reading, &origins).expect("joint candidate");
        (original, reading, joint)
    }

    #[test]
    fn segment_boundaries_share_paths_without_crossing_inside_one_word() {
        let (original, reading, joint) = fixture();
        let costs = AlignmentCosts::default();
        let whole = 0..4;
        let tail = 1..4;
        let cases: &[(&str, &str, &[Range<usize>])] = &[
            ("abuv", "abuv", std::slice::from_ref(&whole)),
            ("xycd", "xycd", std::slice::from_ref(&whole)),
            ("av", "abuv", &[0..1, 2..4]),
            ("buv", "abuv", std::slice::from_ref(&tail)),
        ];
        for &(query, completed, expected_ranges) in cases {
            let program = QueryCompiler::literal_only()
                .compile_single(query)
                .expect("query");
            let graph = &program.terms()[0].graph;
            let input = JointAlignmentInput {
                graph,
                candidate: &joint,
                original: &original,
                reading: &reading,
                romaji_key: false,
                costs,
                max_cells: usize::MAX,
            };
            let mut scratch = JointScoreScratch::default();
            let matched = match_cancellable(&mut scratch, input, &NeverCancelled)
                .expect("joint score")
                .expect("joint path");
            let completed = prepare(completed.to_owned(), Normalization::default());
            let mut ordinary = ScoreScratch::default();
            assert_eq!(
                matched.cost,
                score(&mut ordinary, graph, &completed, costs, usize::MAX)
                    .expect("ordinary score")
                    .expect("ordinary path")
            );
            let traced = trace_cancellable(input, &NeverCancelled)
                .expect("joint trace")
                .expect("joint path");
            assert_eq!(traced.summary, matched);
            assert_eq!(traced.ranges.as_slice(), expected_ranges);
        }
        let impossible = QueryCompiler::literal_only()
            .compile_single("ayuv")
            .expect("query");
        let input = JointAlignmentInput {
            graph: &impossible.terms()[0].graph,
            candidate: &joint,
            original: &original,
            reading: &reading,
            romaji_key: false,
            costs,
            max_cells: usize::MAX,
        };
        assert_eq!(
            match_cancellable(&mut JointScoreScratch::default(), input, &NeverCancelled)
                .expect("joint score"),
            None,
            "one segment cannot use original a and reading y in one path"
        );
    }

    #[test]
    fn mixed_ime_key_path_accepts_two_vowel_omissions_but_not_unbounded_skips() {
        let original_text = "消化器内科";
        let original = prepare(original_text.to_owned(), Normalization::default());
        let source_cut = "消化器".len();
        let program = QueryCompiler::literal_only()
            .compile_single("消化器nka")
            .expect("mixed literal query");
        for (tail, must_match) in [
            ("naika", true),
            ("nka", true),
            ("naxka", false),
            ("naaaika", false),
        ] {
            let key = format!("shoukaki{tail}");
            let reading = prepare(key.clone(), Normalization::default());
            let origins = [
                OriginSpan::new(FieldId::new("stem"), 0, 0..source_cut, 0.."shoukaki".len()),
                OriginSpan::new(
                    FieldId::new("stem"),
                    0,
                    source_cut..original_text.len(),
                    "shoukaki".len()..key.len(),
                ),
            ];
            let candidate = JointCandidate::from_reading(&original, &reading, &origins)
                .expect("ordered key ranges");
            let input = JointAlignmentInput {
                graph: &program.terms()[0].graph,
                candidate: &candidate,
                original: &original,
                reading: &reading,
                romaji_key: true,
                costs: AlignmentCosts::default(),
                max_cells: usize::MAX,
            };
            let scored =
                match_cancellable(&mut JointScoreScratch::default(), input, &NeverCancelled)
                    .expect("bounded key scoring");
            assert_eq!(scored.is_some(), must_match, "key tail {tail}");
            if let Some(scored) = scored {
                let traced = trace_cancellable(input, &NeverCancelled)
                    .expect("bounded key trace")
                    .expect("same key path");
                assert_eq!(traced.summary, scored);
            }
        }
    }

    #[test]
    fn joint_work_limit_and_cancellation_are_explicit() {
        let (original, reading, joint) = fixture();
        let program = QueryCompiler::literal_only()
            .compile_single("abuv")
            .expect("query");
        let input = JointAlignmentInput {
            graph: &program.terms()[0].graph,
            candidate: &joint,
            original: &original,
            reading: &reading,
            romaji_key: false,
            costs: AlignmentCosts::default(),
            max_cells: 1,
        };
        assert!(matches!(
            match_cancellable(&mut JointScoreScratch::default(), input, &NeverCancelled),
            Err(AlignError::ResourceLimit { .. })
        ));
        struct Cancel;
        impl Cancellation for Cancel {
            fn is_cancelled(&self) -> bool {
                true
            }
        }
        let unlimited = JointAlignmentInput {
            max_cells: usize::MAX,
            ..input
        };
        assert_eq!(
            match_cancellable(&mut JointScoreScratch::default(), unlimited, &Cancel),
            Err(AlignError::Cancelled)
        );
    }

    #[test]
    fn ambiguous_provenance_cannot_create_a_joint_candidate() {
        let (original, reading, _) = fixture();
        let field = FieldId::new("stem");
        let crossed = [
            OriginSpan::new(field.clone(), 0, 0..2, 2..4),
            OriginSpan::new(field, 0, 2..4, 0..2),
        ];
        assert!(JointCandidate::from_reading(&original, &reading, &crossed).is_none());
    }

    #[test]
    #[ignore = "manual release-only fixed-candidate Q07 scorer probe"]
    fn joint_release_scorer_probe() {
        let original_text = "消化器外科";
        let reading_text = "しょうかきげか";
        let original = prepare(original_text.to_owned(), Normalization::default());
        let reading = prepare(reading_text.to_owned(), Normalization::default());
        let field = FieldId::new("stem");
        let source_cut = "消化器".len();
        let reading_cut = "しょうかき".len();
        let origins = [
            OriginSpan::new(field.clone(), 0, 0..source_cut, 0..reading_cut),
            OriginSpan::new(
                field,
                0,
                source_cut..original_text.len(),
                reading_cut..reading_text.len(),
            ),
        ];
        let joint = JointCandidate::from_reading(&original, &reading, &origins)
            .expect("two known word ranges");
        let program = QueryCompiler::new(RomanKanaExpander::standard())
            .compile_single("消化器naika")
            .expect("mixed input graph");
        let graph = &program.terms()[0].graph;
        let costs = AlignmentCosts::default();
        let mut ordinary = ScoreScratch::default();
        let mut shared = JointScoreScratch::default();
        let input = JointAlignmentInput {
            graph,
            candidate: &joint,
            original: &original,
            reading: &reading,
            romaji_key: false,
            costs,
            max_cells: usize::MAX,
        };
        const BATCHES: usize = 32;
        const REPEATS: usize = 128;
        let mut ordinary_ns = Vec::with_capacity(BATCHES);
        let mut joint_ns = Vec::with_capacity(BATCHES);
        for batch in 0..BATCHES {
            for mode in [batch % 2, (batch + 1) % 2] {
                let started = Instant::now();
                for _ in 0..REPEATS {
                    if mode == 0 {
                        let left = match_one_string(
                            &mut ordinary,
                            graph,
                            &original,
                            costs,
                            usize::MAX,
                            TermMatch::Fuzzy,
                            &NeverCancelled,
                        )
                        .expect("original score");
                        let right = match_one_string(
                            &mut ordinary,
                            graph,
                            &reading,
                            costs,
                            usize::MAX,
                            TermMatch::Fuzzy,
                            &NeverCancelled,
                        )
                        .expect("reading score");
                        assert!(black_box(left).is_none() && black_box(right).is_none());
                    } else {
                        let result = match_cancellable(&mut shared, input, &NeverCancelled)
                            .expect("joint score");
                        assert!(black_box(result).is_none());
                    }
                }
                let per_call = started.elapsed().as_nanos() / REPEATS as u128;
                if mode == 0 {
                    ordinary_ns.push(per_call);
                } else {
                    joint_ns.push(per_call);
                }
            }
        }
        ordinary_ns.sort_unstable();
        joint_ns.sort_unstable();
        println!(
            "q07_scorer_probe graph_states={} original_chars={} reading_chars={} segments={} option_chars={} direct_two_surface_ns_p50={} direct_two_surface_ns_p95={} joint_ns_p50={} joint_ns_p95={} joint_scratch_bytes={}",
            graph.states.len(),
            original.chars().len(),
            reading.chars().len(),
            joint.segments.len(),
            joint.option_chars(),
            ordinary_ns[BATCHES / 2],
            ordinary_ns[BATCHES * 95 / 100],
            joint_ns[BATCHES / 2],
            joint_ns[BATCHES * 95 / 100],
            shared.retained_capacity_bytes(),
        );
    }
}
