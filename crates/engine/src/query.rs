use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use thiserror::Error;

use crate::japanese::{ExpansionError, JapaneseExpander, LiteralOnly};
use crate::model::{
    AlignmentCosts, InterpretationKind, Limitation, Normalization, TransformationReason,
};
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
    #[error("query contains unsupported invisible character {character:?} at byte {byte}")]
    InvisibleCharacter { character: char, byte: usize },
    #[error("query ends with an incomplete escape at byte {byte}")]
    IncompleteEscape { byte: usize },
    #[error("query has an unterminated {quote} quote starting at byte {byte}")]
    UnterminatedQuote { quote: char, byte: usize },
}

impl From<ExpansionError> for CompileError {
    fn from(value: ExpansionError) -> Self {
        Self::Expansion(value.to_string())
    }
}

/// How one parsed query term may align to a candidate value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TermMatch {
    /// Query characters must stay ordered but may skip candidate characters.
    Fuzzy,
    /// The complete term must occur contiguously in one candidate value.
    Contiguous,
}

/// State retained when a query is parsed while the user is still typing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryInputState {
    Complete,
    IncompleteEscape,
    UnterminatedQuote(char),
}

/// One AND clause in a parsed query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTerm {
    text: String,
    source: Range<usize>,
    match_kind: TermMatch,
}

impl QueryTerm {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn source(&self) -> &Range<usize> {
        &self.source
    }

    #[must_use]
    pub const fn match_kind(&self) -> TermMatch {
        self.match_kind
    }
}

/// Parsed query contract shared by the compiler, ranker, and diagnostics.
///
/// Whitespace outside quotes separates AND clauses. Single or double quotes
/// retain whitespace and request a contiguous literal match. A term containing
/// an ASCII digit or punctuation is also contiguous so `2mg`, `v1.2`, and
/// `C++` cannot become equal merely by skipping candidate characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPlan {
    source: String,
    terms: Vec<QueryTerm>,
    state: QueryInputState,
}

impl QueryPlan {
    pub fn parse(query: impl Into<String>) -> Result<Self, CompileError> {
        parse_query(query.into(), false)
    }

    pub fn parse_incremental(query: impl Into<String>) -> Result<Self, CompileError> {
        parse_query(query.into(), true)
    }

    #[must_use]
    pub fn single(term: impl Into<String>) -> Self {
        let source = term.into();
        let end = source.len();
        Self {
            terms: (!source.is_empty())
                .then(|| QueryTerm {
                    match_kind: protected_term(&source),
                    text: source.clone(),
                    source: 0..end,
                })
                .into_iter()
                .collect(),
            source,
            state: QueryInputState::Complete,
        }
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    #[must_use]
    pub fn terms(&self) -> &[QueryTerm] {
        &self.terms
    }

    #[must_use]
    pub const fn state(&self) -> QueryInputState {
        self.state
    }
}

fn parse_query(source: String, incremental: bool) -> Result<QueryPlan, CompileError> {
    let mut terms = Vec::new();
    let mut text = String::new();
    let mut term_start = None;
    let mut quote = None::<(char, usize)>;
    let mut quoted = false;
    let mut escaped = false;
    let mut escape_byte = 0usize;

    for (byte, character) in source.char_indices() {
        if unsupported_invisible(character) {
            return Err(CompileError::InvisibleCharacter { character, byte });
        }
        if escaped {
            text.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' {
            term_start.get_or_insert(byte);
            escaped = true;
            escape_byte = byte;
            quoted = true;
            continue;
        }
        if let Some((active, _)) = quote {
            if character == active {
                quote = None;
                quoted = true;
            } else {
                text.push(character);
            }
            continue;
        }
        if matches!(character, '\'' | '"') {
            term_start.get_or_insert(byte);
            quote = Some((character, byte));
            quoted = true;
            continue;
        }
        if character.is_whitespace() {
            finish_query_term(&mut terms, &mut text, &mut term_start, byte, quoted);
            quoted = false;
            continue;
        }
        term_start.get_or_insert(byte);
        text.push(character);
    }

    let state = if escaped {
        if !incremental {
            return Err(CompileError::IncompleteEscape { byte: escape_byte });
        }
        text.push('\\');
        QueryInputState::IncompleteEscape
    } else if let Some((active, byte)) = quote {
        if !incremental {
            return Err(CompileError::UnterminatedQuote {
                quote: active,
                byte,
            });
        }
        QueryInputState::UnterminatedQuote(active)
    } else {
        QueryInputState::Complete
    };
    finish_query_term(&mut terms, &mut text, &mut term_start, source.len(), quoted);
    Ok(QueryPlan {
        source,
        terms,
        state,
    })
}

fn finish_query_term(
    terms: &mut Vec<QueryTerm>,
    text: &mut String,
    start: &mut Option<usize>,
    end: usize,
    quoted: bool,
) {
    let Some(source_start) = start.take() else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let match_kind = if quoted {
        TermMatch::Contiguous
    } else {
        protected_term(text)
    };
    terms.push(QueryTerm {
        text: std::mem::take(text),
        source: source_start..end,
        match_kind,
    });
}

fn protected_term(term: &str) -> TermMatch {
    if term
        .chars()
        .any(|character| character.is_ascii_digit() || character.is_ascii_punctuation())
    {
        TermMatch::Contiguous
    } else {
        TermMatch::Fuzzy
    }
}

fn unsupported_invisible(character: char) -> bool {
    matches!(
        character,
        '\u{0000}'..='\u{0008}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000e}'..='\u{001f}'
            | '\u{007f}'..='\u{009f}'
            | '\u{200b}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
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

    pub(crate) fn retained_expander_payload_bytes(&self) -> Option<usize> {
        self.expander.retained_payload_bytes()
    }

    pub fn compile(&self, query: &str) -> Result<QueryProgram, CompileError> {
        self.check_query_bytes(query)?;
        let plan = QueryPlan::parse(query.to_owned())?;
        self.compile_plan_cancellable(&plan, &|| false)
    }

    pub fn compile_single(&self, term: &str) -> Result<QueryProgram, CompileError> {
        self.check_query_bytes(term)?;
        check_invisible_characters(term)?;
        self.compile_plan_cancellable(&QueryPlan::single(term), &|| false)
    }

    pub fn compile_plan(&self, plan: &QueryPlan) -> Result<QueryProgram, CompileError> {
        self.check_query_bytes(plan.source())?;
        check_invisible_characters(plan.source())?;
        self.compile_plan_cancellable(plan, &|| false)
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
        let plan = if single_term {
            check_invisible_characters(query)?;
            QueryPlan::single(query)
        } else {
            QueryPlan::parse_incremental(query.to_owned())?
        };
        self.compile_plan_cancellable(&plan, is_cancelled)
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

    fn compile_plan_cancellable(
        &self,
        plan: &QueryPlan,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<QueryProgram, CompileError> {
        let mut normalized_terms = Vec::new();
        for term in plan.terms() {
            if is_cancelled() {
                return Err(CompileError::Cancelled);
            }
            let normalized = normalize_query(term.text(), self.normalization);
            let duplicate =
                normalized_terms
                    .iter()
                    .any(|(_, known, mode): &(QueryTerm, String, TermMatch)| {
                        known == &normalized && *mode == term.match_kind()
                    });
            if !normalized.is_empty() && !duplicate {
                normalized_terms.push((term.clone(), normalized, term.match_kind()));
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
            .map(|(term, normalized, match_kind)| {
                self.compile_term(term, normalized, match_kind, is_cancelled)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(QueryProgram(Arc::new(QueryProgramData {
            terms: compiled,
            dictionary_generation: self.dictionary_generation,
            limits: self.limits,
            limitations: Vec::new(),
            input_state: plan.state(),
        })))
    }

    fn compile_term(
        &self,
        term: QueryTerm,
        normalized: String,
        match_kind: TermMatch,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TermProgram, CompileError> {
        let original = term.text;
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
                reason: TransformationReason::Literal,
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
        if match_kind == TermMatch::Fuzzy {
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
                    reason: expansion
                        .transformation_reason()
                        .unwrap_or_else(|| default_reason(expansion.kind())),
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
        }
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
            source: term.source,
            match_kind,
        })
    }
}

fn check_invisible_characters(query: &str) -> Result<(), CompileError> {
    for (byte, character) in query.char_indices() {
        if unsupported_invisible(character) {
            return Err(CompileError::InvisibleCharacter { character, byte });
        }
    }
    Ok(())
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

    #[must_use]
    pub fn input_state(&self) -> QueryInputState {
        self.0.input_state
    }

    pub(crate) fn terms(&self) -> &[TermProgram] {
        &self.0.terms
    }

    /// Interpretation kinds retained by each AND term after graph deduplication.
    pub(crate) fn diagnostic_interpretations(&self) -> Vec<Vec<InterpretationKind>> {
        self.0
            .terms
            .iter()
            .map(|term| {
                let mut kinds = Vec::new();
                for state in &term.graph.states {
                    if let Some(interpretation) = state.accepting
                        && !kinds.contains(&interpretation.kind)
                    {
                        kinds.push(interpretation.kind);
                    }
                }
                kinds
            })
            .collect()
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
    input_state: QueryInputState,
}

#[derive(Debug)]
pub(crate) struct TermProgram {
    pub original: String,
    pub normalized: Arc<str>,
    pub graph: QueryGraph,
    pub source: Range<usize>,
    pub match_kind: TermMatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interpretation {
    pub kind: InterpretationKind,
    pub cost: u32,
    pub reason: TransformationReason,
}

impl Interpretation {
    pub(crate) fn order_key(self) -> (u32, u8, u8) {
        let kind = match self.kind {
            InterpretationKind::Literal => 0,
            InterpretationKind::Kana => 1,
            InterpretationKind::DictionaryExact => 2,
            InterpretationKind::DictionaryPrefix => 3,
        };
        let reason = u8::from(self.reason == TransformationReason::Typo);
        (self.cost, kind, reason)
    }
}

fn default_reason(kind: InterpretationKind) -> TransformationReason {
    match kind {
        InterpretationKind::Literal => TransformationReason::Literal,
        InterpretationKind::Kana => TransformationReason::Kana,
        InterpretationKind::DictionaryExact => TransformationReason::DictionaryExact,
        InterpretationKind::DictionaryPrefix => TransformationReason::DictionaryPrefix,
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

    /// Bounded complete kana paths for first-stage index hints. This does not
    /// constrain the matcher: paths missed by the visit budget still run in
    /// the full scan. The compiled trie shares prefixes, so avoid rebuilding
    /// every dictionary path just to schedule early candidates.
    pub(crate) fn priority_kana_paths(&self, max_paths: usize) -> Vec<String> {
        let mut result = Vec::new();
        let mut path = String::new();
        let mut visited = 0;
        self.collect_priority_kana_paths(0, 0, &mut path, &mut result, max_paths, &mut visited);
        result
    }

    fn collect_priority_kana_paths(
        &self,
        state: usize,
        depth: usize,
        path: &mut String,
        result: &mut Vec<String>,
        max_paths: usize,
        visited: &mut usize,
    ) {
        const MAX_VISITED_STATES: usize = 256;
        const MAX_PATH_CHARS: usize = 64;
        if *visited == MAX_VISITED_STATES || result.len() == max_paths {
            return;
        }
        *visited += 1;
        if self.states[state]
            .accepting
            .is_some_and(|accepted| accepted.kind == InterpretationKind::Kana)
            && !path.is_empty()
        {
            result.push(path.clone());
        }
        if depth == MAX_PATH_CHARS {
            return;
        }
        for edge in self.outgoing(state) {
            if *visited == MAX_VISITED_STATES || result.len() == max_paths {
                break;
            }
            path.push(edge.ch);
            self.collect_priority_kana_paths(edge.to, depth + 1, path, result, max_paths, visited);
            path.pop();
        }
    }

    pub(crate) fn single_path(&self) -> Option<&[char]> {
        self.single_path.as_deref()
    }

    pub(crate) fn single_path_interpretation(&self) -> Option<Interpretation> {
        let mut state = 0usize;
        for character in self.single_path()? {
            state = self
                .outgoing(state)
                .iter()
                .find(|edge| edge.ch == *character)?
                .to;
        }
        self.states.get(state)?.accepting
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
    fn query_plan_keeps_quoted_and_escaped_values_in_one_and_clause() {
        let query = "foo \"bar baz\" a\\ b";
        let plan = QueryPlan::parse(query).expect("parse");
        assert_eq!(
            plan.terms().iter().map(QueryTerm::text).collect::<Vec<_>>(),
            ["foo", "bar baz", "a b"]
        );
        assert_eq!(plan.terms()[0].match_kind(), TermMatch::Fuzzy);
        assert_eq!(plan.terms()[1].match_kind(), TermMatch::Contiguous);
        assert_eq!(plan.terms()[2].match_kind(), TermMatch::Contiguous);
        assert_eq!(&query[plan.terms()[1].source().clone()], "\"bar baz\"");
        assert_eq!(&query[plan.terms()[2].source().clone()], "a\\ b");
    }

    #[test]
    fn incomplete_input_is_retained_until_the_user_finishes_typing() {
        let open = QueryPlan::parse_incremental("foo \"bar").expect("open quote");
        assert_eq!(open.state(), QueryInputState::UnterminatedQuote('"'));
        assert_eq!(open.terms()[1].text(), "bar");
        assert!(matches!(
            QueryPlan::parse("foo \"bar"),
            Err(CompileError::UnterminatedQuote { .. })
        ));
        let escaped = QueryPlan::parse_incremental("foo\\").expect("partial escape");
        assert_eq!(escaped.state(), QueryInputState::IncompleteEscape);
        assert!(matches!(
            QueryPlan::parse("foo\\"),
            Err(CompileError::IncompleteEscape { .. })
        ));
    }

    #[test]
    fn protected_terms_remain_literal_and_reject_invisible_paste() {
        let expander =
            StaticExpander::new().with("v1.2", "v1.3", InterpretationKind::DictionaryExact);
        let compiler = QueryCompiler::new(expander);
        let plan = QueryPlan::parse("2mg v1.2 C++\nfoo").expect("terms");
        assert_eq!(plan.terms().len(), 4);
        assert_eq!(plan.terms()[3].text(), "foo");
        assert!(
            plan.terms()[..3]
                .iter()
                .all(|term| term.match_kind() == TermMatch::Contiguous)
        );
        let program = compiler.compile("v1.2").expect("protected compile");
        assert_eq!(
            program.terms()[0]
                .graph
                .states
                .iter()
                .filter(|state| state.accepting.is_some())
                .count(),
            1
        );
        assert!(matches!(
            compiler.compile_single("foo\u{200b}bar"),
            Err(CompileError::InvisibleCharacter { byte: 3, .. })
        ));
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
            reason: TransformationReason::Literal,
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
