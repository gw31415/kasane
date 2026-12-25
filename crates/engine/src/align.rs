use thiserror::Error;

use crate::joint::JointScoreScratch;
use crate::model::AlignmentCosts;
use crate::model::{InterpretationKind, TransformationReason};
use crate::normalize::{Boundary, PreparedText};
use crate::query::{Interpretation, QueryGraph, TermMatch};

const MODE_COUNT: usize = 3;
const BEFORE: usize = 0;
const CONTIGUOUS: usize = 1;
const GAP: usize = 2;
const INFINITE: u32 = u32::MAX;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub(crate) enum AlignError {
    #[error("alignment requires {actual} DP cells; limit is {limit}")]
    ResourceLimit { actual: usize, limit: usize },
    #[error("alignment was cancelled")]
    Cancelled,
}

pub(crate) trait Cancellation {
    fn is_cancelled(&self) -> bool;
}

#[derive(Debug, Clone, Copy, Default)]
#[cfg(test)]
pub(crate) struct NeverCancelled;

#[cfg(test)]
impl Cancellation for NeverCancelled {
    #[inline]
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy)]
struct Cell<M> {
    cost: u32,
    mark: M,
}

impl<M: Copy + Default> Cell<M> {
    fn unreachable() -> Self {
        Self {
            cost: INFINITE,
            mark: M::default(),
        }
    }
}

#[derive(Debug)]
struct Scratch<M> {
    current: Vec<Cell<M>>,
    next: Vec<Cell<M>>,
    current_active: Vec<usize>,
    next_active: Vec<usize>,
}

impl<M> Default for Scratch<M> {
    fn default() -> Self {
        Self {
            current: Vec::new(),
            next: Vec::new(),
            current_active: Vec::new(),
            next_active: Vec::new(),
        }
    }
}

impl<M> Scratch<M> {
    fn retained_capacity_bytes(&self) -> usize {
        (self.current.capacity() + self.next.capacity()) * std::mem::size_of::<Cell<M>>()
            + (self.current_active.capacity() + self.next_active.capacity())
                * std::mem::size_of::<usize>()
    }
}

impl<M: Copy + Default> Scratch<M> {
    fn reset(&mut self, states: usize, root: M) {
        let cells = states.saturating_mul(MODE_COUNT);
        for index in self.current_active.drain(..) {
            self.current[index] = Cell::unreachable();
        }
        for index in self.next_active.drain(..) {
            self.next[index] = Cell::unreachable();
        }
        self.current.resize(cells, Cell::unreachable());
        self.next.resize(cells, Cell::unreachable());
        self.current[BEFORE] = Cell {
            cost: 0,
            mark: root,
        };
        self.current_active.push(BEFORE);
    }
}

/// Buffers of the score-only fuzzy matcher. A cell is valid only while its
/// state's bit is set in the matching bitset.
#[derive(Debug, Default)]
struct FastScratch {
    /// Gap cost less `gap_extend * position`, so a skipped character costs no
    /// work, and the packed mark.
    gap: Vec<(i64, u32)>,
    gap_set: Vec<u64>,
    /// Cost and packed mark of states matched at the previous position.
    previous: Vec<(u32, u32)>,
    previous_set: Vec<u64>,
    next: Vec<(u32, u32)>,
    next_set: Vec<u64>,
}

impl FastScratch {
    fn retained_capacity_bytes(&self) -> usize {
        self.gap.capacity() * std::mem::size_of::<(i64, u32)>()
            + (self.previous.capacity() + self.next.capacity()) * std::mem::size_of::<(u32, u32)>()
            + (self.gap_set.capacity() + self.previous_set.capacity() + self.next_set.capacity())
                * std::mem::size_of::<u64>()
    }

    fn reset(&mut self, states: usize) {
        self.gap.resize(states, (0, 0));
        self.previous.resize(states, (0, 0));
        self.next.resize(states, (0, 0));
        for set in [
            &mut self.gap_set,
            &mut self.previous_set,
            &mut self.next_set,
        ] {
            set.clear();
            set.resize(states.div_ceil(64), 0);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ScoreScratch {
    inner: Scratch<MatchMark>,
    fast: FastScratch,
    pub(crate) joint: JointScoreScratch,
}

impl ScoreScratch {
    pub(crate) fn retained_capacity_bytes(&self) -> usize {
        self.inner.retained_capacity_bytes()
            + self.fast.retained_capacity_bytes()
            + self.joint.retained_capacity_bytes()
    }
}

trait TracePolicy {
    type Mark: Copy + Default;

    fn root(&mut self) -> Self::Mark;
    fn matched(&mut self, previous: Self::Mark, candidate_position: usize) -> Self::Mark;
}

#[derive(Debug, Clone, Copy, Default)]
struct MatchMark {
    first: usize,
    last: usize,
    length: usize,
    contiguous: bool,
}

#[derive(Default)]
struct ScoreTrace;

impl TracePolicy for ScoreTrace {
    type Mark = MatchMark;

    fn root(&mut self) -> MatchMark {
        MatchMark::default()
    }

    fn matched(&mut self, previous: MatchMark, candidate_position: usize) -> MatchMark {
        MatchMark {
            first: if previous.length == 0 {
                candidate_position
            } else {
                previous.first
            },
            last: candidate_position,
            length: previous.length + 1,
            contiguous: previous.length == 0
                || (previous.contiguous && previous.last + 1 == candidate_position),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TraceNode {
    previous: usize,
    position: usize,
}

#[derive(Default)]
struct TraceArena {
    nodes: Vec<TraceNode>,
}

impl TraceArena {
    fn positions(&self, mut mark: usize) -> Vec<usize> {
        let mut positions = Vec::new();
        while mark != 0 {
            let node = self.nodes[mark - 1];
            positions.push(node.position);
            mark = node.previous;
        }
        positions.reverse();
        positions
    }
}

impl TracePolicy for TraceArena {
    type Mark = usize;

    fn root(&mut self) -> usize {
        self.nodes.clear();
        0
    }

    fn matched(&mut self, previous: usize, candidate_position: usize) -> usize {
        self.nodes.push(TraceNode {
            previous,
            position: candidate_position,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AlignmentSummary {
    pub cost: u32,
    pub interpretation: InterpretationKind,
    pub reason: TransformationReason,
    pub quality: AlignmentQuality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlignmentQuality {
    Exact,
    Boundary,
    Prefix,
    Contiguous,
    Subsequence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlignmentTrace {
    pub summary: AlignmentSummary,
    pub positions: Vec<usize>,
}

#[cfg(test)]
pub(crate) fn score(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
) -> Result<Option<u32>, AlignError> {
    score_cancellable(scratch, graph, candidate, costs, max_cells, &NeverCancelled)
}

#[cfg(test)]
pub(crate) fn score_cancellable<C>(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<u32>, AlignError>
where
    C: Cancellation,
{
    run(
        &mut scratch.inner,
        &mut ScoreTrace,
        graph,
        candidate,
        costs,
        max_cells,
        cancellation,
    )
    .map(|best| best.map(|value| value.cost))
}

pub(crate) fn match_cancellable<C>(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    match_kind: TermMatch,
    cancellation: &C,
) -> Result<Option<AlignmentSummary>, AlignError>
where
    C: Cancellation,
{
    match match_kind {
        TermMatch::Fuzzy => {
            if let Some(exact) =
                exact_single_path_summary(graph, candidate, max_cells, cancellation)?
            {
                return Ok(Some(exact));
            }
            fast_match(scratch, graph, candidate, costs, max_cells, cancellation)
        }
        TermMatch::Contiguous => contiguous_best(graph, candidate, costs, max_cells, cancellation)
            .map(|best| best.map(|(_, summary)| summary)),
    }
}

#[cfg(test)]
pub(crate) fn trace(
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    match_kind: TermMatch,
) -> Result<Option<AlignmentTrace>, AlignError> {
    trace_cancellable(
        graph,
        candidate,
        costs,
        max_cells,
        match_kind,
        &NeverCancelled,
    )
}

pub(crate) fn trace_cancellable<C>(
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    match_kind: TermMatch,
    cancellation: &C,
) -> Result<Option<AlignmentTrace>, AlignError>
where
    C: Cancellation,
{
    if match_kind == TermMatch::Contiguous {
        return contiguous_match(graph, candidate, costs, max_cells, cancellation);
    }
    if let Some(summary) = exact_single_path_summary(graph, candidate, max_cells, cancellation)? {
        return Ok(Some(AlignmentTrace {
            summary,
            positions: (0..candidate.chars().len()).collect(),
        }));
    }
    let mut scratch = Scratch::default();
    let mut traces = TraceArena::default();
    run(
        &mut scratch,
        &mut traces,
        graph,
        candidate,
        costs,
        max_cells,
        cancellation,
    )
    .map(|best| {
        best.map(|value| {
            let positions = traces.positions(value.mark);
            AlignmentTrace {
                summary: AlignmentSummary {
                    cost: value.cost,
                    interpretation: value.interpretation.kind,
                    reason: value.interpretation.reason,
                    quality: positions_quality(candidate, &positions),
                },
                positions,
            }
        })
    })
}

fn fuzzy_match_reference<C>(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<AlignmentSummary>, AlignError>
where
    C: Cancellation,
{
    run(
        &mut scratch.inner,
        &mut ScoreTrace,
        graph,
        candidate,
        costs,
        max_cells,
        cancellation,
    )
    .map(|best| {
        best.map(|value| AlignmentSummary {
            cost: value.cost,
            interpretation: value.interpretation.kind,
            reason: value.interpretation.reason,
            quality: mark_quality(candidate, value.mark),
        })
    })
}

fn boundary_bonus(boundary: Boundary, costs: AlignmentCosts) -> u32 {
    match boundary {
        Boundary::None => 0,
        Boundary::Word => costs.boundary_bonus,
        Boundary::Uppercase => costs
            .boundary_bonus
            .saturating_add(costs.uppercase_boundary_bonus),
    }
}

/// No alignment against `length` characters can cost more than this.
fn cost_upper_bound(graph: &QueryGraph, length: usize, costs: AlignmentCosts) -> u128 {
    let per_position = u128::from(costs.leading)
        + u128::from(costs.gap_open)
        + u128::from(costs.gap_extend)
        + u128::from(costs.trailing);
    per_position * (length as u128 + 1) + u128::from(graph.max_interpretation_cost())
}

/// Whether matching `length` characters can neither report a resource limit nor
/// yield a cost that overflows once `added_cost` is added to it.
pub(crate) fn match_cannot_fail(
    graph: &QueryGraph,
    length: usize,
    costs: AlignmentCosts,
    max_cells: usize,
    match_kind: TermMatch,
    added_cost: u32,
) -> bool {
    let within_limit = match match_kind {
        TermMatch::Fuzzy => {
            graph
                .states
                .len()
                .saturating_mul(length)
                .saturating_mul(MODE_COUNT)
                <= max_cells
        }
        TermMatch::Contiguous => graph
            .single_path()
            .is_none_or(|path| path.len().saturating_mul(length) <= max_cells),
    };
    within_limit
        && cost_upper_bound(graph, length, costs) + u128::from(added_cost) <= u128::from(u32::MAX)
}

/// Score-only equivalent of [`fuzzy_match_reference`].
///
/// Cells are visited in the reference's order (state, then contiguous before
/// gap, then edge), so equal costs resolve to the same interpretation and
/// quality. Only the root can precede the first match. A mark packs the first
/// matched position and, in the low bit, whether the match is contiguous.
fn fast_match<C>(
    scratch: &mut ScoreScratch,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<AlignmentSummary>, AlignError>
where
    C: Cancellation,
{
    let characters = candidate.chars();
    let length = characters.len();
    // Below these bounds the reference never saturates and a mark fits.
    let alphabet = graph
        .alphabet()
        .filter(|_| length < 1 << 31 && cost_upper_bound(graph, length, costs) < 1 << 31);
    let Some(alphabet) = alphabet else {
        return fuzzy_match_reference(scratch, graph, candidate, costs, max_cells, cancellation);
    };
    let required = graph
        .states
        .len()
        .saturating_mul(length)
        .saturating_mul(MODE_COUNT);
    if required > max_cells {
        return Err(AlignError::ResourceLimit {
            actual: required,
            limit: max_cells,
        });
    }
    if !graph.may_match(candidate.char_mask) {
        return Ok(None);
    }
    if cancellation.is_cancelled() {
        return Err(AlignError::Cancelled);
    }

    let scratch = &mut scratch.fast;
    scratch.reset(graph.states.len());
    let gap_extend = i64::from(costs.gap_extend);
    let mut any_previous = false;
    let mut best: Option<(u32, Interpretation, u32, usize)> = None;
    for (position, candidate_char) in characters.iter().enumerate() {
        if position != 0 && position & 4_095 == 0 && cancellation.is_cancelled() {
            return Err(AlignError::Cancelled);
        }
        let sources = alphabet.sources(candidate_char.ch);
        if sources.is_none() && !any_previous {
            continue;
        }
        let gap_offset = gap_extend * position as i64;
        let mut any_next = false;
        if let Some(sources) = sources {
            let bonus = boundary_bonus(candidate_char.boundary, costs);
            let trailing = costs
                .trailing
                .saturating_mul(saturating_u32(length - position - 1));
            let mut step = |state: usize, cost: u32, mark: u32| {
                let edges = graph.outgoing(state);
                let first = edges.partition_point(|edge| edge.ch < candidate_char.ch);
                for edge in edges[first..]
                    .iter()
                    .take_while(|edge| edge.ch == candidate_char.ch)
                {
                    let (word, bit) = (edge.to / 64, 1u64 << (edge.to % 64));
                    if scratch.next_set[word] & bit != 0 && cost >= scratch.next[edge.to].0 {
                        continue;
                    }
                    scratch.next_set[word] |= bit;
                    scratch.next[edge.to] = (cost, mark);
                    any_next = true;
                    if let Some(interpretation) = graph.states[edge.to].accepting {
                        let total = add(add(cost, trailing), interpretation.cost);
                        if best.is_none_or(|(current, known, ..)| {
                            (total, interpretation.order_key()) < (current, known.order_key())
                        }) {
                            best = Some((total, interpretation, mark, position));
                        }
                    }
                }
            };
            if sources[0] & 1 != 0 {
                // `position` fits in 31 bits and `leading * position` in the
                // cost bound checked above.
                let start = position as u32;
                step(
                    0,
                    (costs.leading * start).saturating_sub(bonus),
                    start << 1 | 1,
                );
            }
            for (word, &source_word) in sources.iter().enumerate() {
                let mut pending =
                    (scratch.previous_set[word] | scratch.gap_set[word]) & source_word;
                while pending != 0 {
                    let low = pending.trailing_zeros();
                    let state = word * 64 + low as usize;
                    let bit = 1u64 << low;
                    pending ^= bit;
                    if scratch.previous_set[word] & bit != 0 {
                        let (cost, mark) = scratch.previous[state];
                        step(state, cost, mark);
                    }
                    if scratch.gap_set[word] & bit != 0 {
                        let (normalized, mark) = scratch.gap[state];
                        // Reachable gap costs are below the cost bound.
                        let cost = (normalized + gap_offset) as u32;
                        step(state, cost.saturating_sub(bonus), mark & !1);
                    }
                }
            }
        }
        if any_previous {
            for word in 0..scratch.previous_set.len() {
                let mut pending = std::mem::take(&mut scratch.previous_set[word]);
                while pending != 0 {
                    let low = pending.trailing_zeros();
                    let state = word * 64 + low as usize;
                    let bit = 1u64 << low;
                    pending ^= bit;
                    let (cost, mark) = scratch.previous[state];
                    let normalized = i64::from(cost) + i64::from(costs.gap_open) - gap_offset;
                    if scratch.gap_set[word] & bit == 0 || normalized <= scratch.gap[state].0 {
                        scratch.gap_set[word] |= bit;
                        scratch.gap[state] = (normalized, mark);
                    }
                }
            }
        }
        std::mem::swap(&mut scratch.previous, &mut scratch.next);
        std::mem::swap(&mut scratch.previous_set, &mut scratch.next_set);
        any_previous = any_next;
    }
    Ok(best.map(|(cost, interpretation, mark, end)| {
        let first = (mark >> 1) as usize;
        let contiguous = mark & 1 != 0;
        AlignmentSummary {
            cost,
            interpretation: interpretation.kind,
            reason: interpretation.reason,
            quality: mark_quality(
                candidate,
                MatchMark {
                    first,
                    last: end,
                    length: if contiguous { end - first + 1 } else { 0 },
                    contiguous,
                },
            ),
        }
    }))
}

fn exact_single_path_summary<C>(
    graph: &QueryGraph,
    candidate: &PreparedText,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<AlignmentSummary>, AlignError>
where
    C: Cancellation,
{
    let Some(path) = graph.single_path() else {
        return Ok(None);
    };
    if path.len() != candidate.chars().len()
        || !path
            .iter()
            .zip(candidate.chars())
            .all(|(left, right)| *left == right.ch)
    {
        return Ok(None);
    }
    let required = graph
        .states
        .len()
        .saturating_mul(candidate.chars().len())
        .saturating_mul(MODE_COUNT);
    if required > max_cells {
        return Err(AlignError::ResourceLimit {
            actual: required,
            limit: max_cells,
        });
    }
    if cancellation.is_cancelled() {
        return Err(AlignError::Cancelled);
    }
    let Some(interpretation) = graph.single_path_interpretation() else {
        return Ok(None);
    };
    Ok(Some(AlignmentSummary {
        cost: interpretation.cost,
        interpretation: interpretation.kind,
        reason: interpretation.reason,
        quality: AlignmentQuality::Exact,
    }))
}

fn run<P, C>(
    scratch: &mut Scratch<P::Mark>,
    trace: &mut P,
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<Best<P::Mark>>, AlignError>
where
    P: TracePolicy,
    C: Cancellation,
{
    let required = graph
        .states
        .len()
        .saturating_mul(candidate.chars().len())
        .saturating_mul(MODE_COUNT);
    if required > max_cells {
        return Err(AlignError::ResourceLimit {
            actual: required,
            limit: max_cells,
        });
    }
    if !graph.may_match(candidate.char_mask) {
        return Ok(None);
    }
    if let Some(path) = graph.single_path()
        && !contains_subsequence(path, candidate, cancellation)?
    {
        return Ok(None);
    }

    scratch.reset(graph.states.len(), trace.root());
    let mut best: Option<Best<P::Mark>> = None;
    let mut processed_cells = 0usize;
    let mut next_cancel_check = 4_096usize;
    if cancellation.is_cancelled() {
        return Err(AlignError::Cancelled);
    }
    for (candidate_position, candidate_char) in candidate.chars().iter().enumerate() {
        for &cell_index in &scratch.current_active {
            processed_cells = processed_cells.saturating_add(1);
            if processed_cells >= next_cancel_check {
                if cancellation.is_cancelled() {
                    return Err(AlignError::Cancelled);
                }
                next_cancel_check = processed_cells.saturating_add(4_096);
            }
            let state = cell_index / MODE_COUNT;
            let mode = cell_index % MODE_COUNT;
            let from = scratch.current[cell_index];

            match mode {
                BEFORE => update_sparse(
                    &mut scratch.next,
                    &mut scratch.next_active,
                    state * MODE_COUNT + BEFORE,
                    add(from.cost, costs.leading),
                    from.mark,
                ),
                CONTIGUOUS => update_sparse(
                    &mut scratch.next,
                    &mut scratch.next_active,
                    state * MODE_COUNT + GAP,
                    add(add(from.cost, costs.gap_open), costs.gap_extend),
                    from.mark,
                ),
                GAP => update_sparse(
                    &mut scratch.next,
                    &mut scratch.next_active,
                    state * MODE_COUNT + GAP,
                    add(from.cost, costs.gap_extend),
                    from.mark,
                ),
                _ => unreachable!("there are exactly three alignment modes"),
            }

            for edge in graph.outgoing(state) {
                if edge.ch != candidate_char.ch {
                    continue;
                }
                let boundary_bonus = if mode == CONTIGUOUS {
                    0
                } else {
                    boundary_bonus(candidate_char.boundary, costs)
                };
                let matched_cost = from.cost.saturating_sub(boundary_bonus);
                let target_index = edge.to * MODE_COUNT + CONTIGUOUS;
                let target = scratch.next[target_index];
                let mark = if matched_cost < target.cost {
                    let mark = trace.matched(from.mark, candidate_position);
                    update_sparse(
                        &mut scratch.next,
                        &mut scratch.next_active,
                        target_index,
                        matched_cost,
                        mark,
                    );
                    mark
                } else {
                    target.mark
                };
                if let Some(interpretation) = graph.states[edge.to].accepting {
                    let trailing = candidate
                        .chars()
                        .len()
                        .saturating_sub(candidate_position + 1);
                    let total = add(
                        add(
                            matched_cost,
                            costs.trailing.saturating_mul(saturating_u32(trailing)),
                        ),
                        interpretation.cost,
                    );
                    if best.is_none_or(|current| {
                        (total, interpretation.order_key())
                            < (current.cost, current.interpretation.order_key())
                    }) {
                        best = Some(Best {
                            cost: total,
                            mark,
                            interpretation,
                        });
                    }
                }
            }
        }
        for &index in &scratch.current_active {
            scratch.current[index] = Cell::unreachable();
        }
        scratch.current_active.clear();
        scratch.next_active.sort_unstable();
        std::mem::swap(&mut scratch.current, &mut scratch.next);
        std::mem::swap(&mut scratch.current_active, &mut scratch.next_active);
    }
    Ok(best)
}

fn mark_quality(candidate: &PreparedText, mark: MatchMark) -> AlignmentQuality {
    if mark.first == 0 && mark.length == candidate.chars().len() && mark.contiguous {
        AlignmentQuality::Exact
    } else if mark.first == 0 && mark.contiguous {
        AlignmentQuality::Prefix
    } else if mark.contiguous && candidate.chars()[mark.first].boundary != Boundary::None {
        AlignmentQuality::Boundary
    } else if mark.contiguous {
        AlignmentQuality::Contiguous
    } else {
        AlignmentQuality::Subsequence
    }
}

fn positions_quality(candidate: &PreparedText, positions: &[usize]) -> AlignmentQuality {
    if positions.len() == candidate.chars().len()
        && positions.iter().copied().eq(0..candidate.chars().len())
    {
        AlignmentQuality::Exact
    } else if positions.iter().copied().eq(0..positions.len()) {
        AlignmentQuality::Prefix
    } else if positions
        .windows(2)
        .all(|window| window[1] == window[0] + 1)
    {
        if candidate.chars()[positions[0]].boundary != Boundary::None {
            AlignmentQuality::Boundary
        } else {
            AlignmentQuality::Contiguous
        }
    } else {
        AlignmentQuality::Subsequence
    }
}

fn contiguous_match<C>(
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<AlignmentTrace>, AlignError>
where
    C: Cancellation,
{
    let best = contiguous_best(graph, candidate, costs, max_cells, cancellation)?;
    Ok(best.map(|(start, summary)| {
        let length = graph.single_path().map_or(0, <[char]>::len);
        AlignmentTrace {
            summary,
            positions: (start..start + length).collect(),
        }
    }))
}

/// The cheapest, then earliest, occurrence of a single-path term and its start.
fn contiguous_best<C>(
    graph: &QueryGraph,
    candidate: &PreparedText,
    costs: AlignmentCosts,
    max_cells: usize,
    cancellation: &C,
) -> Result<Option<(usize, AlignmentSummary)>, AlignError>
where
    C: Cancellation,
{
    let Some(path) = graph.single_path() else {
        return Ok(None);
    };
    if path.is_empty() || path.len() > candidate.chars().len() {
        return Ok(None);
    }
    let required = path.len().saturating_mul(candidate.chars().len());
    if required > max_cells {
        return Err(AlignError::ResourceLimit {
            actual: required,
            limit: max_cells,
        });
    }
    if !graph.may_match(candidate.char_mask) {
        return Ok(None);
    }
    let Some(interpretation) = graph.single_path_interpretation() else {
        return Ok(None);
    };
    let mut best: Option<(u32, usize)> = None;
    for start in 0..=candidate.chars().len() - path.len() {
        if start & 4_095 == 0 && cancellation.is_cancelled() {
            return Err(AlignError::Cancelled);
        }
        if !path
            .iter()
            .zip(&candidate.chars()[start..start + path.len()])
            .all(|(left, right)| *left == right.ch)
        {
            continue;
        }
        let trailing = candidate.chars().len() - start - path.len();
        let cost = costs
            .leading
            .saturating_mul(saturating_u32(start))
            .saturating_sub(boundary_bonus(candidate.chars()[start].boundary, costs))
            .saturating_add(costs.trailing.saturating_mul(saturating_u32(trailing)))
            .saturating_add(interpretation.cost);
        if best.is_none_or(|current| (cost, start) < current) {
            best = Some((cost, start));
        }
    }
    Ok(best.map(|(cost, start)| {
        let quality = if start == 0 && path.len() == candidate.chars().len() {
            AlignmentQuality::Exact
        } else if start == 0 {
            AlignmentQuality::Prefix
        } else if candidate.chars()[start].boundary != Boundary::None {
            AlignmentQuality::Boundary
        } else {
            AlignmentQuality::Contiguous
        };
        let summary = AlignmentSummary {
            cost,
            interpretation: interpretation.kind,
            reason: interpretation.reason,
            quality,
        };
        (start, summary)
    }))
}

fn contains_subsequence<C>(
    query: &[char],
    candidate: &PreparedText,
    cancellation: &C,
) -> Result<bool, AlignError>
where
    C: Cancellation,
{
    let mut next = 0usize;
    for (position, candidate_char) in candidate.chars().iter().enumerate() {
        if position & 4_095 == 0 && cancellation.is_cancelled() {
            return Err(AlignError::Cancelled);
        }
        if query.get(next) == Some(&candidate_char.ch) {
            next += 1;
            if next == query.len() {
                return Ok(true);
            }
        }
    }
    Ok(query.is_empty())
}

fn update_sparse<M: Copy>(
    cells: &mut [Cell<M>],
    active: &mut Vec<usize>,
    index: usize,
    cost: u32,
    mark: M,
) {
    let cell = &mut cells[index];
    if cost < cell.cost {
        if cell.cost == INFINITE {
            active.push(index);
        }
        *cell = Cell { cost, mark };
    }
}

fn add(left: u32, right: u32) -> u32 {
    left.saturating_add(right).min(INFINITE - 1)
}

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use crate::japanese::{RomanKanaExpander, StaticExpander};
    use crate::model::{InterpretationKind, Normalization};
    use crate::normalize::prepare;
    use crate::query::QueryCompiler;
    use crate::romaji::RomajiTableBuilder;

    use super::*;

    fn graph(paths: &[(&str, &str)]) -> crate::query::QueryProgram {
        let expander = paths
            .iter()
            .fold(StaticExpander::new(), |expander, (key, value)| {
                expander.with(*key, *value, InterpretationKind::DictionaryExact)
            });
        QueryCompiler::new(expander)
            .compile(paths[0].0)
            .expect("compile")
    }

    #[test]
    fn query_characters_cannot_be_skipped_or_cross_paths() {
        let program = graph(&[("x", "ab"), ("x", "cd")]);
        let candidate = prepare("ad".to_owned(), Normalization::default());
        let mut scratch = ScoreScratch::default();
        assert_eq!(
            score(
                &mut scratch,
                &program.terms()[0].graph,
                &candidate,
                AlignmentCosts::default(),
                usize::MAX,
            )
            .expect("align"),
            None
        );
    }

    #[test]
    fn score_and_trace_use_the_same_cost() {
        let program = QueryCompiler::literal_only()
            .compile("vsc")
            .expect("compile");
        let candidate = prepare("Visual Studio Code".to_owned(), Normalization::default());
        let mut scratch = ScoreScratch::default();
        let score = score(
            &mut scratch,
            &program.terms()[0].graph,
            &candidate,
            AlignmentCosts::default(),
            usize::MAX,
        )
        .expect("align")
        .expect("match");
        let traced = trace(
            &program.terms()[0].graph,
            &candidate,
            AlignmentCosts::default(),
            usize::MAX,
            TermMatch::Fuzzy,
        )
        .expect("trace")
        .expect("match");
        assert_eq!(score, traced.summary.cost);
        assert_eq!(traced.positions.len(), 3);
    }

    #[test]
    fn contiguous_match_beats_a_gap() {
        let program = QueryCompiler::literal_only()
            .compile("abc")
            .expect("compile");
        let contiguous = prepare("abc".to_owned(), Normalization::default());
        let gap = prepare("a_b_c".to_owned(), Normalization::default());
        let mut scratch = ScoreScratch::default();
        let a = score(
            &mut scratch,
            &program.terms()[0].graph,
            &contiguous,
            AlignmentCosts::default(),
            usize::MAX,
        )
        .expect("align")
        .expect("match");
        let b = score(
            &mut scratch,
            &program.terms()[0].graph,
            &gap,
            AlignmentCosts::default(),
            usize::MAX,
        )
        .expect("align")
        .expect("match");
        assert!(a < b);
    }

    #[test]
    fn dynamic_program_matches_a_small_exhaustive_oracle() {
        let expander = StaticExpander::new()
            .with("x", "ab", InterpretationKind::DictionaryExact)
            .with("x", "ac", InterpretationKind::DictionaryExact);
        let program = QueryCompiler::new(expander).compile("x").expect("compile");
        let graph = &program.terms()[0].graph;
        let costs = AlignmentCosts {
            boundary_bonus: 0,
            ..AlignmentCosts::default()
        };
        let paths = [("x", 0), ("ab", 0), ("ac", 0)];
        let alphabet = ['a', 'b', 'c', 'x', '_'];
        let mut scratch = ScoreScratch::default();

        for length in 0usize..=4 {
            let count = alphabet.len().pow(length as u32);
            for mut encoded in 0..count {
                let mut candidate = String::with_capacity(length);
                for _ in 0..length {
                    candidate.push(alphabet[encoded % alphabet.len()]);
                    encoded /= alphabet.len();
                }
                let prepared = prepare(candidate, Normalization::default());
                let actual =
                    score(&mut scratch, graph, &prepared, costs, usize::MAX).expect("align");
                let expected = paths
                    .iter()
                    .filter_map(|(path, interpretation)| {
                        exhaustive_cost(path, &prepared, costs).map(|cost| cost + interpretation)
                    })
                    .min();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn exact_single_path_fast_path_matches_the_general_dynamic_program() {
        let alphabet = ['a', 'b'];
        let mut values = vec![String::new()];
        for length in 1usize..=4 {
            let count = alphabet.len().pow(length as u32);
            for mut encoded in 0..count {
                let mut value = String::with_capacity(length);
                for _ in 0..length {
                    value.push(alphabet[encoded % alphabet.len()]);
                    encoded /= alphabet.len();
                }
                values.push(value);
            }
        }

        for query in values.iter().filter(|value| !value.is_empty()) {
            let program = QueryCompiler::literal_only()
                .compile(query)
                .expect("compile");
            let graph = &program.terms()[0].graph;
            for candidate in &values {
                let prepared = prepare(candidate.clone(), Normalization::default());
                let mut fast_scratch = ScoreScratch::default();
                let fast = match_cancellable(
                    &mut fast_scratch,
                    graph,
                    &prepared,
                    AlignmentCosts::default(),
                    usize::MAX,
                    TermMatch::Fuzzy,
                    &NeverCancelled,
                )
                .expect("fast match");
                let mut reference_scratch = ScoreScratch::default();
                let reference = fuzzy_match_reference(
                    &mut reference_scratch,
                    graph,
                    &prepared,
                    AlignmentCosts::default(),
                    usize::MAX,
                    &NeverCancelled,
                )
                .expect("reference match");
                assert_eq!(fast, reference, "query={query:?} candidate={candidate:?}");
            }

            let prepared = prepare(query.clone(), Normalization::default());
            let mut fast_scratch = ScoreScratch::default();
            let fast = match_cancellable(
                &mut fast_scratch,
                graph,
                &prepared,
                AlignmentCosts::default(),
                1,
                TermMatch::Fuzzy,
                &NeverCancelled,
            );
            let mut reference_scratch = ScoreScratch::default();
            let reference = fuzzy_match_reference(
                &mut reference_scratch,
                graph,
                &prepared,
                AlignmentCosts::default(),
                1,
                &NeverCancelled,
            );
            assert_eq!(fast, reference, "resource limit changed for {query:?}");
        }

        for (query, candidate) in [("É", "é"), ("東京", "東京"), ("カナ", "かな")] {
            let program = QueryCompiler::literal_only()
                .compile(query)
                .expect("compile Unicode query");
            let graph = &program.terms()[0].graph;
            let prepared = prepare(candidate.to_owned(), Normalization::default());
            let mut fast_scratch = ScoreScratch::default();
            let fast = match_cancellable(
                &mut fast_scratch,
                graph,
                &prepared,
                AlignmentCosts::default(),
                usize::MAX,
                TermMatch::Fuzzy,
                &NeverCancelled,
            )
            .expect("fast Unicode match");
            let mut reference_scratch = ScoreScratch::default();
            let reference = fuzzy_match_reference(
                &mut reference_scratch,
                graph,
                &prepared,
                AlignmentCosts::default(),
                usize::MAX,
                &NeverCancelled,
            )
            .expect("reference Unicode match");
            assert_eq!(fast, reference, "query={query:?} candidate={candidate:?}");
        }
    }

    #[test]
    fn fast_matcher_agrees_with_the_reference() {
        let table = RomajiTableBuilder::empty()
            .add("x", ["あ", "い"])
            .add("ka", ["か"])
            .add("ko", ["こ"])
            .build()
            .expect("table");
        let mut wide = StaticExpander::new();
        for reading in [
            "abababababab東京",
            "babababababa京都",
            "kokokokokokoかこ",
            "akakakakakakあい",
            "oboboboboboboいか",
            "bkbkbkbkbkbkこあ",
        ] {
            wide = wide.with("ab", reading, InterpretationKind::DictionaryExact);
        }
        let programs = [
            QueryCompiler::literal_only().compile("abka"),
            QueryCompiler::literal_only().compile("東京a"),
            QueryCompiler::new(RomanKanaExpander::default()).compile("kako"),
            QueryCompiler::new(
                StaticExpander::new()
                    .with("ab", "東京", InterpretationKind::DictionaryExact)
                    .with_cost("ab", "京", InterpretationKind::DictionaryPrefix, 3)
                    .with("ab", "a_b", InterpretationKind::Kana)
                    .with("ab", "ba", InterpretationKind::DictionaryExact)
                    .with("ab", "aab", InterpretationKind::DictionaryExact)
                    .with("ab", "かこ", InterpretationKind::Kana),
            )
            .compile("ab"),
            QueryCompiler::new(RomanKanaExpander::with_table(table)).compile("xkaxko"),
            QueryCompiler::new(wide).compile("ab"),
        ]
        .map(|program| program.expect("compile"));
        assert!(
            programs
                .iter()
                .any(|program| program.terms()[0].graph.states.len() > 64)
        );
        let cost_sets = [
            AlignmentCosts::default(),
            AlignmentCosts {
                gap_extend: 0,
                ..AlignmentCosts::default()
            },
            AlignmentCosts {
                leading: 0,
                trailing: 3,
                ..AlignmentCosts::default()
            },
            AlignmentCosts {
                boundary_bonus: 40,
                uppercase_boundary_bonus: 90,
                ..AlignmentCosts::default()
            },
            // Fails the overflow guard.
            AlignmentCosts {
                leading: u32::MAX / 2,
                gap_open: u32::MAX / 2,
                ..AlignmentCosts::default()
            },
        ];
        let alphabet = [
            'a', 'a', 'b', 'b', 'k', 'o', 'x', 'A', 'B', 'K', '_', ' ', '/', 'あ', 'い', 'か',
            'こ', '東', '京',
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let mut scratch = ScoreScratch::default();
        let mut reference_scratch = ScoreScratch::default();
        let (mut cases, mut matches) = (0, 0);
        for program in &programs {
            let graph = &program.terms()[0].graph;
            for round in 0..300 {
                let mut text = String::new();
                if round % 2 == 0 {
                    for _ in 0..random(20) {
                        text.push(alphabet[random(alphabet.len())]);
                    }
                } else {
                    // Scatter noise through an accepted path.
                    let mut node = 0;
                    while !graph.outgoing(node).is_empty()
                        && (graph.states[node].accepting.is_none() || random(3) != 0)
                    {
                        while random(4) == 0 {
                            text.push(alphabet[random(alphabet.len())]);
                        }
                        let edges = graph.outgoing(node);
                        let edge = edges[random(edges.len())];
                        text.push(edge.ch);
                        node = edge.to;
                    }
                    if random(2) == 0 {
                        text.push(alphabet[random(alphabet.len())]);
                    }
                }
                let candidate = prepare(text.clone(), Normalization::default());
                for costs in cost_sets {
                    let fast = fast_match(
                        &mut scratch,
                        graph,
                        &candidate,
                        costs,
                        usize::MAX,
                        &NeverCancelled,
                    );
                    let reference = fuzzy_match_reference(
                        &mut reference_scratch,
                        graph,
                        &candidate,
                        costs,
                        usize::MAX,
                        &NeverCancelled,
                    );
                    assert_eq!(fast, reference, "text={text:?} costs={costs:?}");
                    cases += 1;
                    matches += usize::from(matches!(fast, Ok(Some(_))));
                }
            }
        }
        assert!(matches * 3 > cases, "{matches} of {cases} matched");
    }

    #[test]
    #[ignore = "manual release-only exact single-path scorer comparison"]
    fn exact_single_path_release_probe() {
        let iterations = std::env::var("KASANE_EXACT_FAST_PATH_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1_000_000);
        let program = QueryCompiler::literal_only()
            .compile("needlemark")
            .expect("compile");
        let graph = &program.terms()[0].graph;
        let candidate = prepare("needlemark".to_owned(), Normalization::default());
        let costs = AlignmentCosts::default();

        let mut fast_scratch = ScoreScratch::default();
        let fast_started = std::time::Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                match_cancellable(
                    &mut fast_scratch,
                    graph,
                    &candidate,
                    costs,
                    usize::MAX,
                    TermMatch::Fuzzy,
                    &NeverCancelled,
                )
                .expect("fast match"),
            );
        }
        let fast_ns = fast_started.elapsed().as_nanos();

        let mut reference_scratch = ScoreScratch::default();
        let reference_started = std::time::Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(
                fuzzy_match_reference(
                    &mut reference_scratch,
                    graph,
                    &candidate,
                    costs,
                    usize::MAX,
                    &NeverCancelled,
                )
                .expect("reference match"),
            );
        }
        let reference_ns = reference_started.elapsed().as_nanos();
        println!(
            "iterations={iterations} fast_total_ns={fast_ns} reference_total_ns={reference_ns} fast_ns_per_call={} reference_ns_per_call={}",
            fast_ns / iterations as u128,
            reference_ns / iterations as u128,
        );
    }

    fn exhaustive_cost(
        query: &str,
        candidate: &PreparedText,
        costs: AlignmentCosts,
    ) -> Option<u32> {
        fn visit(
            query: &[char],
            candidate: &PreparedText,
            costs: AlignmentCosts,
            query_position: usize,
            candidate_start: usize,
            positions: &mut Vec<usize>,
            best: &mut Option<u32>,
        ) {
            if query_position == query.len() {
                let first = positions[0];
                let mut cost = costs.leading * saturating_u32(first);
                cost = cost.saturating_sub(bonus_at(candidate, first, costs));
                for pair in positions.windows(2) {
                    let skipped = pair[1] - pair[0] - 1;
                    if skipped > 0 {
                        cost = add(cost, costs.gap_open);
                        cost = add(cost, costs.gap_extend * saturating_u32(skipped));
                        cost = cost.saturating_sub(bonus_at(candidate, pair[1], costs));
                    }
                }
                cost = add(
                    cost,
                    costs.trailing
                        * saturating_u32(candidate.chars().len() - positions.last().unwrap() - 1),
                );
                if best.is_none_or(|current| cost < current) {
                    *best = Some(cost);
                }
                return;
            }
            for position in candidate_start..candidate.chars().len() {
                if candidate.chars()[position].ch == query[query_position] {
                    positions.push(position);
                    visit(
                        query,
                        candidate,
                        costs,
                        query_position + 1,
                        position + 1,
                        positions,
                        best,
                    );
                    positions.pop();
                }
            }
        }

        let query = query.chars().collect::<Vec<_>>();
        if query.is_empty() {
            return Some(0);
        }
        let mut best = None;
        visit(
            &query,
            candidate,
            costs,
            0,
            0,
            &mut Vec::with_capacity(query.len()),
            &mut best,
        );
        best
    }

    fn bonus_at(candidate: &PreparedText, position: usize, costs: AlignmentCosts) -> u32 {
        match candidate.chars()[position].boundary {
            Boundary::None => 0,
            Boundary::Word => costs.boundary_bonus,
            Boundary::Uppercase => costs
                .boundary_bonus
                .saturating_add(costs.uppercase_boundary_bonus),
        }
    }
}
