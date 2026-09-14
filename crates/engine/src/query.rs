use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use thiserror::Error;

use crate::japanese::{ExpansionError, JapaneseExpander, LiteralOnly};
use crate::model::{AlignmentCosts, InterpretationKind, Limitation, Normalization};
use crate::normalize::{normalize_query, normalize_query_into};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    pub max_query_bytes: usize,
    pub max_terms: usize,
    pub max_term_chars: usize,
    pub max_expansions_per_term: usize,
    pub max_states_per_term: usize,
    pub max_edges_per_term: usize,
    pub max_dp_cells: usize,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            max_query_bytes: 4 * 1024,
            max_terms: 32,
            max_term_chars: 256,
            max_expansions_per_term: 4_096,
            max_states_per_term: 65_536,
            max_edges_per_term: 131_072,
            max_dp_cells: 16 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CompileError {
    #[error("query compilation was superseded by a newer query")]
    Cancelled,
    #[error("query is {actual} bytes; limit is {limit}")]
    QueryBytes { actual: usize, limit: usize },
    #[error("query has {actual} terms; limit is {limit}")]
    Terms { actual: usize, limit: usize },
    #[error("term has {actual} characters; limit is {limit}")]
    TermCharacters { actual: usize, limit: usize },
    #[error("term `{term}` exceeded the expansion limit of {limit}")]
    Expansions { term: String, limit: usize },
    #[error("term `{term}` graph has {actual} states; limit is {limit}")]
    GraphStates {
        term: String,
        actual: usize,
        limit: usize,
    },
    #[error("term `{term}` graph has {actual} edges; limit is {limit}")]
    GraphEdges {
        term: String,
        actual: usize,
        limit: usize,
    },
    #[error("Japanese expansion failed: {0}")]
    Expansion(String),
}

impl From<ExpansionError> for CompileError {
    fn from(value: ExpansionError) -> Self {
        Self::Expansion(value.to_string())
    }
}

#[derive(Clone)]
pub struct QueryCompiler {
    expander: Arc<dyn JapaneseExpander>,
    dictionary_generation: u64,
    normalization: Normalization,
    costs: AlignmentCosts,
    limits: QueryLimits,
}

impl fmt::Debug for QueryCompiler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryCompiler")
            .field("expander", &self.expander)
            .field("dictionary_generation", &self.dictionary_generation)
            .field("normalization", &self.normalization)
            .field("costs", &self.costs)
            .field("limits", &self.limits)
            .finish()
    }
}

impl QueryCompiler {
    #[must_use]
    pub fn new<E>(expander: E) -> Self
    where
        E: JapaneseExpander,
    {
        let dictionary_generation = expander.generation();
        Self {
            expander: Arc::new(expander),
            dictionary_generation,
            normalization: Normalization::default(),
            costs: AlignmentCosts::default(),
            limits: QueryLimits::default(),
        }
    }

    #[must_use]
    pub fn literal_only() -> Self {
        Self::new(LiteralOnly)
    }

    #[must_use]
    pub const fn normalization(mut self, normalization: Normalization) -> Self {
        self.normalization = normalization;
        self
    }

    #[must_use]
    pub const fn costs(mut self, costs: AlignmentCosts) -> Self {
        self.costs = costs;
        self
    }

    #[must_use]
    pub const fn limits(mut self, limits: QueryLimits) -> Self {
        self.limits = limits;
        self
    }

    pub(crate) fn with_shared_expander(&self, expander: Arc<dyn JapaneseExpander>) -> Self {
        Self {
            expander,
            dictionary_generation: self.dictionary_generation.wrapping_add(1),
            normalization: self.normalization,
            costs: self.costs,
            limits: self.limits,
        }
    }

    pub fn compile(&self, query: &str) -> Result<QueryProgram, CompileError> {
        self.compile_cancellable(query, false, &|| false)
    }

    pub fn compile_single(&self, term: &str) -> Result<QueryProgram, CompileError> {
        self.compile_cancellable(term, true, &|| false)
    }

    pub(crate) fn compile_cancellable(
        &self,
        query: &str,
        single_term: bool,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<QueryProgram, CompileError> {
        self.check_query_bytes(query)?;
        if is_cancelled() {
            return Err(CompileError::Cancelled);
        }
        if single_term {
            self.compile_terms(std::iter::once(query), is_cancelled)
        } else {
            self.compile_terms(query.split_whitespace(), is_cancelled)
        }
    }

    fn check_query_bytes(&self, query: &str) -> Result<(), CompileError> {
        if query.len() > self.limits.max_query_bytes {
            Err(CompileError::QueryBytes {
                actual: query.len(),
                limit: self.limits.max_query_bytes,
            })
        } else {
            Ok(())
        }
    }

    fn compile_terms<'a, I>(
        &self,
        terms: I,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<QueryProgram, CompileError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut normalized_terms = Vec::new();
        for raw in terms {
            if is_cancelled() {
                return Err(CompileError::Cancelled);
            }
            let normalized = normalize_query(raw, self.normalization);
            let duplicate = normalized_terms
                .iter()
                .any(|(_, known): &(String, String)| known == &normalized);
            if !normalized.is_empty() && !duplicate {
                normalized_terms.push((raw.to_owned(), normalized));
            }
        }
        if normalized_terms.len() > self.limits.max_terms {
            return Err(CompileError::Terms {
                actual: normalized_terms.len(),
                limit: self.limits.max_terms,
            });
        }

        let compiled = normalized_terms
            .into_iter()
            .map(|(original, normalized)| self.compile_term(original, normalized, is_cancelled))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(QueryProgram(Arc::new(QueryProgramData {
            terms: compiled,
            dictionary_generation: self.dictionary_generation,
            limits: self.limits,
            limitations: Vec::new(),
        })))
    }

    fn compile_term(
        &self,
        original: String,
        normalized: String,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TermProgram, CompileError> {
        if is_cancelled() {
            return Err(CompileError::Cancelled);
        }
        let normalized = Arc::<str>::from(normalized);
        let character_count = normalized.chars().count();
        if character_count > self.limits.max_term_chars {
            return Err(CompileError::TermCharacters {
                actual: character_count,
                limit: self.limits.max_term_chars,
            });
        }

        let mut graph = QueryGraphBuilder::new();
        match graph.insert(
            &normalized,
            Interpretation {
                kind: InterpretationKind::Literal,
                cost: 0,
            },
            self.limits,
            true,
        ) {
            InsertResult::Inserted | InsertResult::Duplicate => {}
            InsertResult::PathLimit => unreachable!("the literal path is always admitted"),
            InsertResult::StatesExceeded(actual) => {
                return Err(CompileError::GraphStates {
                    term: original,
                    actual,
                    limit: self.limits.max_states_per_term,
                });
            }
            InsertResult::EdgesExceeded(actual) => {
                return Err(CompileError::GraphEdges {
                    term: original,
                    actual,
                    limit: self.limits.max_edges_per_term,
                });
            }
        }
        let mut emitted = 0usize;
        let mut exceeded = false;
        let mut cancelled = false;
        let mut build_limit = None;
        let mut expansion_text = String::new();
        self.expander.expand(&normalized, &mut |expansion| {
            if is_cancelled() {
                cancelled = true;
                return false;
            }
            normalize_query_into(expansion.text(), self.normalization, &mut expansion_text);
            if expansion_text.is_empty() {
                return true;
            }
            let kind_cost = match expansion.kind() {
                InterpretationKind::DictionaryPrefix => self.costs.prefix_interpretation,
                _ => 0,
            };
            let interpretation = Interpretation {
                kind: expansion.kind(),
                cost: kind_cost.saturating_add(expansion.cost()),
            };
            match graph.insert(
                &expansion_text,
                interpretation,
                self.limits,
                emitted < self.limits.max_expansions_per_term,
            ) {
                InsertResult::Inserted => emitted += 1,
                InsertResult::Duplicate => {}
                InsertResult::PathLimit => {
                    exceeded = true;
                    return false;
                }
                InsertResult::StatesExceeded(actual) => {
                    build_limit = Some(BuildLimit::States(actual));
                    return false;
                }
                InsertResult::EdgesExceeded(actual) => {
                    build_limit = Some(BuildLimit::Edges(actual));
                    return false;
                }
            }
            true
        })?;
        if cancelled || is_cancelled() {
            return Err(CompileError::Cancelled);
        }
        if exceeded {
            return Err(CompileError::Expansions {
                term: original,
                limit: self.limits.max_expansions_per_term,
            });
        }
        if let Some(limit) = build_limit {
            return match limit {
                BuildLimit::States(actual) => Err(CompileError::GraphStates {
                    term: original,
                    actual,
                    limit: self.limits.max_states_per_term,
                }),
                BuildLimit::Edges(actual) => Err(CompileError::GraphEdges {
                    term: original,
                    actual,
                    limit: self.limits.max_edges_per_term,
                }),
            };
        }

        let graph = graph.finish();
        if graph.states.len() > self.limits.max_states_per_term {
            return Err(CompileError::GraphStates {
                term: original,
                actual: graph.states.len(),
                limit: self.limits.max_states_per_term,
            });
        }
        if graph.edges.len() > self.limits.max_edges_per_term {
            return Err(CompileError::GraphEdges {
                term: original,
                actual: graph.edges.len(),
                limit: self.limits.max_edges_per_term,
            });
        }

        debug_assert!(graph.is_acyclic_and_reachable());
        Ok(TermProgram {
            original,
            normalized,
            graph,
        })
    }
}

#[derive(Clone)]
pub struct QueryProgram(pub(crate) Arc<QueryProgramData>);

impl fmt::Debug for QueryProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryProgram")
            .field("terms", &self.0.terms)
            .field("dictionary_generation", &self.0.dictionary_generation)
            .field("limits", &self.0.limits)
            .finish()
    }
}

impl QueryProgram {
    #[must_use]
    pub fn term_count(&self) -> usize {
        self.0.terms.len()
    }

    #[must_use]
    pub fn state_count(&self) -> usize {
        self.0
            .terms
            .iter()
            .map(|term| term.graph.states.len())
            .sum()
    }

    #[must_use]
    pub fn dictionary_generation(&self) -> u64 {
        self.0.dictionary_generation
    }

    pub fn original_terms(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.terms.iter().map(|term| term.original.as_str())
    }

    pub fn normalized_terms(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.terms.iter().map(|term| term.normalized.as_ref())
    }

    pub(crate) fn terms(&self) -> &[TermProgram] {
        &self.0.terms
    }

    pub(crate) fn limits(&self) -> QueryLimits {
        self.0.limits
    }

    pub(crate) fn limitations(&self) -> &[Limitation] {
        &self.0.limitations
    }
}

#[derive(Debug)]
pub(crate) struct QueryProgramData {
    terms: Vec<TermProgram>,
    dictionary_generation: u64,
    limits: QueryLimits,
    limitations: Vec<Limitation>,
}

#[derive(Debug)]
pub(crate) struct TermProgram {
    pub original: String,
    pub normalized: Arc<str>,
    pub graph: QueryGraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interpretation {
    pub kind: InterpretationKind,
    pub cost: u32,
}

impl Interpretation {
    fn order_key(self) -> (u32, u8) {
        let kind = match self.kind {
            InterpretationKind::Literal => 0,
            InterpretationKind::Kana => 1,
            InterpretationKind::DictionaryExact => 2,
            InterpretationKind::DictionaryPrefix => 3,
        };
        (self.cost, kind)
    }
}

#[derive(Debug)]
pub(crate) struct QueryGraph {
    pub states: Vec<State>,
    pub edges: Vec<Edge>,
    single_path: Option<Box<[char]>>,
    single_path_ascii_mask: u128,
}

#[derive(Debug)]
pub(crate) struct State {
    pub first_edge: usize,
    pub edge_count: usize,
    pub accepting: Option<Interpretation>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Edge {
    pub ch: char,
    pub to: usize,
}

#[derive(Default)]
struct BuildState {
    edges: BTreeMap<char, usize>,
    accepting: Option<Interpretation>,
}

struct QueryGraphBuilder {
    building: Vec<BuildState>,
    edge_count: usize,
    path_count: usize,
    single_path: Option<Box<[char]>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsertResult {
    Inserted,
    Duplicate,
    PathLimit,
    StatesExceeded(usize),
    EdgesExceeded(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildLimit {
    States(usize),
    Edges(usize),
}

impl QueryGraphBuilder {
    fn new() -> Self {
        Self {
            building: vec![BuildState::default()],
            edge_count: 0,
            path_count: 0,
            single_path: None,
        }
    }

    /// Inserts one borrowed path directly into the prefix arena. All budgets
    /// are checked before any nodes are allocated.
    fn insert(
        &mut self,
        path: &str,
        interpretation: Interpretation,
        limits: QueryLimits,
        allow_new_path: bool,
    ) -> InsertResult {
        if self.building.len() > limits.max_states_per_term {
            return InsertResult::StatesExceeded(self.building.len());
        }
        if self.edge_count > limits.max_edges_per_term {
            return InsertResult::EdgesExceeded(self.edge_count);
        }

        let mut state = 0usize;
        let mut additional = 0usize;
        for (position, ch) in path.chars().enumerate() {
            if let Some(next) = self.building[state].edges.get(&ch) {
                state = *next;
            } else {
                additional = path.chars().count().saturating_sub(position);
                break;
            }
        }
        let is_new = additional != 0 || self.building[state].accepting.is_none();
        if is_new && !allow_new_path {
            return InsertResult::PathLimit;
        }
        let required_states = self.building.len().saturating_add(additional);
        if required_states > limits.max_states_per_term {
            return InsertResult::StatesExceeded(required_states);
        }
        let required_edges = self.edge_count.saturating_add(additional);
        if required_edges > limits.max_edges_per_term {
            return InsertResult::EdgesExceeded(required_edges);
        }

        let mut state = 0usize;
        for ch in path.chars() {
            let next = if let Some(next) = self.building[state].edges.get(&ch) {
                *next
            } else {
                let next = self.building.len();
                self.building.push(BuildState::default());
                self.building[state].edges.insert(ch, next);
                self.edge_count += 1;
                next
            };
            state = next;
        }
        let is_new = self.building[state].accepting.is_none();
        match &mut self.building[state].accepting {
            Some(current) if interpretation.order_key() < current.order_key() => {
                *current = interpretation;
            }
            None => self.building[state].accepting = Some(interpretation),
            Some(_) => {}
        }
        if is_new {
            self.path_count += 1;
            if self.path_count == 1 {
                self.single_path = Some(path.chars().collect::<Vec<_>>().into_boxed_slice());
            } else {
                self.single_path = None;
            }
        }
        if is_new {
            InsertResult::Inserted
        } else {
            InsertResult::Duplicate
        }
    }

    fn finish(self) -> QueryGraph {
        let single_path = self.single_path;
        let single_path_ascii_mask = single_path.as_deref().map_or(0, |path| {
            path.iter().fold(0u128, |mask, &ch| {
                if ch.is_ascii() {
                    mask | (1u128 << (ch as u32))
                } else {
                    mask
                }
            })
        });
        let edge_count = self.building.iter().map(|state| state.edges.len()).sum();
        let mut edges = Vec::with_capacity(edge_count);
        let mut states = Vec::with_capacity(self.building.len());
        for state in self.building {
            let first_edge = edges.len();
            edges.extend(state.edges.into_iter().map(|(ch, to)| Edge { ch, to }));
            states.push(State {
                first_edge,
                edge_count: edges.len() - first_edge,
                accepting: state.accepting,
            });
        }
        QueryGraph {
            states,
            edges,
            single_path,
            single_path_ascii_mask,
        }
    }
}

impl QueryGraph {
    pub(crate) fn outgoing(&self, state: usize) -> &[Edge] {
        let state = &self.states[state];
        &self.edges[state.first_edge..state.first_edge + state.edge_count]
    }

    pub(crate) fn single_path(&self) -> Option<&[char]> {
        self.single_path.as_deref()
    }

    pub(crate) fn single_path_ascii_mask(&self) -> u128 {
        self.single_path_ascii_mask
    }

    fn is_acyclic_and_reachable(&self) -> bool {
        if self.states.is_empty() {
            return false;
        }
        let mut seen = vec![false; self.states.len()];
        seen[0] = true;
        for from in 0..self.states.len() {
            if !seen[from] {
                continue;
            }
            for edge in self.outgoing(from) {
                if edge.to <= from || edge.to >= self.states.len() {
                    return false;
                }
                seen[edge.to] = true;
            }
        }
        seen.into_iter().all(std::convert::identity)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::japanese::StaticExpander;

    #[test]
    fn compiler_keeps_literal_and_deduplicates_terms_and_paths() {
        let expander = StaticExpander::new()
            .with("kensaku", "検索", InterpretationKind::DictionaryExact)
            .with("kensaku", "検索", InterpretationKind::DictionaryPrefix);
        let program = QueryCompiler::new(expander)
            .compile("kensaku kensaku")
            .expect("compile");
        assert_eq!(program.term_count(), 1);
        let accepting = program.terms()[0]
            .graph
            .states
            .iter()
            .filter_map(|state| state.accepting)
            .collect::<Vec<_>>();
        assert_eq!(accepting.len(), 2);
        assert!(
            accepting
                .iter()
                .any(|value| value.kind == InterpretationKind::Literal)
        );
        assert!(
            accepting
                .iter()
                .any(|value| value.kind == InterpretationKind::DictionaryExact)
        );
    }

    #[test]
    fn single_term_preserves_whitespace() {
        let program = QueryCompiler::literal_only()
            .compile_single("a b")
            .expect("compile");
        assert_eq!(program.term_count(), 1);
        assert_eq!(program.terms()[0].normalized.as_ref(), "a b");
    }

    #[test]
    fn graph_is_a_prefix_arena_without_cross_path_edges() {
        let expander = StaticExpander::new()
            .with("x", "ab", InterpretationKind::DictionaryExact)
            .with("x", "cd", InterpretationKind::DictionaryExact);
        let program = QueryCompiler::new(expander).compile("x").expect("compile");
        assert!(program.terms()[0].graph.is_acyclic_and_reachable());
    }

    #[test]
    fn duplicate_expansions_do_not_consume_the_unique_path_budget() {
        let expander = StaticExpander::new()
            .with("x", "同じ", InterpretationKind::DictionaryExact)
            .with("x", "同じ", InterpretationKind::DictionaryPrefix)
            .with("x", "同じ", InterpretationKind::DictionaryExact);
        let limits = QueryLimits {
            max_expansions_per_term: 1,
            ..QueryLimits::default()
        };

        let program = QueryCompiler::new(expander)
            .limits(limits)
            .compile("x")
            .expect("one unique expansion fits");
        assert_eq!(
            program.terms()[0]
                .graph
                .states
                .iter()
                .filter(|state| state.accepting.is_some())
                .count(),
            2
        );
    }

    #[test]
    fn graph_budgets_are_checked_before_the_arena_is_mutated() {
        let interpretation = Interpretation {
            kind: InterpretationKind::Literal,
            cost: 0,
        };
        let mut graph = QueryGraphBuilder::new();
        let limits = QueryLimits {
            max_states_per_term: 3,
            max_edges_per_term: 2,
            ..QueryLimits::default()
        };
        assert_eq!(
            graph.insert("ab", interpretation, limits, true),
            InsertResult::Inserted
        );
        let before = (graph.building.len(), graph.edge_count, graph.path_count);
        assert_eq!(
            graph.insert("abc", interpretation, limits, true),
            InsertResult::StatesExceeded(4)
        );
        assert_eq!(
            (graph.building.len(), graph.edge_count, graph.path_count),
            before
        );

        let edge_limited = QueryLimits {
            max_states_per_term: 10,
            max_edges_per_term: 2,
            ..QueryLimits::default()
        };
        assert_eq!(
            graph.insert("abc", interpretation, edge_limited, true),
            InsertResult::EdgesExceeded(3)
        );
        assert_eq!(
            (graph.building.len(), graph.edge_count, graph.path_count),
            before
        );
    }

    #[test]
    fn compilation_stops_when_a_newer_query_supersedes_it() {
        let expander = StaticExpander::new()
            .with("x", "一", InterpretationKind::DictionaryExact)
            .with("x", "二", InterpretationKind::DictionaryExact);
        let checks = AtomicUsize::new(0);
        let result = QueryCompiler::new(expander)
            .compile_cancellable("x", false, &|| checks.fetch_add(1, Ordering::Relaxed) >= 2);

        assert_eq!(result.expect_err("cancelled"), CompileError::Cancelled);
    }
}
