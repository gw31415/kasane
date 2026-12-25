use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use thiserror::Error;

use crate::japanese::{ExpansionError, JapaneseExpander, LiteralOnly, SharedExpansion};
use crate::model::{
    AlignmentCosts, InterpretationKind, Limitation, Normalization, TransformationReason,
};
use crate::normalize::{char_bit, normalize_query, normalize_query_into};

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
                if active == '\''
                    && source.as_bytes().get(byte + 1).is_some()
                    && crate::romaji::ime_n_apostrophe_at(source.as_bytes(), byte)
                {
                    text.push(character);
                } else {
                    quote = None;
                    quoted = true;
                }
            } else {
                text.push(character);
            }
            continue;
        }
        if character == '\'' && crate::romaji::ime_n_apostrophe_at(source.as_bytes(), byte) {
            term_start.get_or_insert(byte);
            text.push(character);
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
    if term.as_bytes().iter().enumerate().any(|(position, byte)| {
        byte.is_ascii_digit()
            || (byte.is_ascii_punctuation()
                && *byte != b'-'
                && !crate::romaji::ime_n_apostrophe_at(term.as_bytes(), position))
    }) {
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
        let mut scoring_order = (0..compiled.len()).collect::<Vec<_>>();
        scoring_order.sort_by_key(|index| compiled[*index].scoring_order_key(*index));
        Ok(QueryProgram(Arc::new(QueryProgramData {
            terms: compiled,
            scoring_order,
            dictionary_generation: self.dictionary_generation,
            limits: self.limits,
            limitations: Vec::new(),
            input_state: plan.state(),
            all_occurrences: false,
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
        let shared_kana = (match_kind == TermMatch::Fuzzy)
            .then(|| self.expander.shared_mixed_kana_segments(&normalized))
            .flatten();
        let mut emitted = 0usize;
        let mut exceeded = false;
        let mut cancelled = false;
        let mut build_limit = None;
        let mut expansion_text = String::new();
        let mut shared_expansions = Vec::<SharedExpansion>::new();
        // A pure Han original and pure ASCII candidate key may use the
        // observed ASCII letters as a necessary filter only if no input-side
        // alternative introduces its own ASCII spelling.
        let mut key_ascii_literal_only = true;
        if match_kind == TermMatch::Fuzzy && shared_kana.is_none() {
            let mut shared_cancelled = false;
            let mut shared_exceeded = false;
            self.expander.expand_for_query(
                &normalized,
                &mut |expansion| {
                    if is_cancelled() {
                        cancelled = true;
                        return false;
                    }
                    normalize_query_into(expansion.text(), self.normalization, &mut expansion_text);
                    if expansion_text.is_empty() {
                        return true;
                    }
                    if expansion_text
                        .bytes()
                        .any(|byte| byte.is_ascii_alphabetic())
                    {
                        key_ascii_literal_only = false;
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
                },
                &mut |shared| {
                    if is_cancelled() {
                        shared_cancelled = true;
                        return false;
                    }
                    if shared_expansions.len() >= self.limits.max_expansions_per_term {
                        shared_exceeded = true;
                        return false;
                    }
                    shared_expansions.push(shared);
                    true
                },
            )?;
            cancelled |= shared_cancelled;
            exceeded |= shared_exceeded;
            if shared_expansions
                .iter()
                .any(SharedExpansion::contains_ascii_letters)
            {
                key_ascii_literal_only = false;
            }
        } else if match_kind == TermMatch::Fuzzy {
            let mut shared_cancelled = false;
            let mut shared_exceeded = false;
            self.expander
                .shared_expansions_for_query(&normalized, &mut |shared| {
                    if is_cancelled() {
                        shared_cancelled = true;
                        return false;
                    }
                    if shared_expansions.len() >= self.limits.max_expansions_per_term {
                        shared_exceeded = true;
                        return false;
                    }
                    shared_expansions.push(shared);
                    true
                })?;
            cancelled |= shared_cancelled;
            exceeded |= shared_exceeded;
            if shared_expansions
                .iter()
                .any(SharedExpansion::contains_ascii_letters)
            {
                key_ascii_literal_only = false;
            }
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

        let mut graph = graph.finish();
        if let Some(segments) = shared_kana {
            if segments
                .iter()
                .flatten()
                .any(|option| option.bytes().any(|byte| byte.is_ascii_alphabetic()))
            {
                key_ascii_literal_only = false;
            }
            graph
                .append_shared_kana_segments(&segments, self.limits)
                .map_err(|limit| match limit {
                    BuildLimit::States(actual) => CompileError::GraphStates {
                        term: original.clone(),
                        actual,
                        limit: self.limits.max_states_per_term,
                    },
                    BuildLimit::Edges(actual) => CompileError::GraphEdges {
                        term: original.clone(),
                        actual,
                        limit: self.limits.max_edges_per_term,
                    },
                })?;
        }
        graph
            .append_shared_expansions(
                &shared_expansions,
                self.costs.prefix_interpretation,
                self.limits,
            )
            .map_err(|limit| match limit {
                BuildLimit::States(actual) => CompileError::GraphStates {
                    term: original.clone(),
                    actual,
                    limit: self.limits.max_states_per_term,
                },
                BuildLimit::Edges(actual) => CompileError::GraphEdges {
                    term: original.clone(),
                    actual,
                    limit: self.limits.max_edges_per_term,
                },
            })?;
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
            key_ascii_literal_only,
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
    /// Highlights every non-overlapping occurrence of each term in the text
    /// its best match is in, like the `g` flag of a regular expression,
    /// instead of the best match only. Only a program not yet shared (fresh
    /// from the compiler) takes it; returns whether it did.
    pub(crate) fn set_all_occurrences(&mut self, enabled: bool) -> bool {
        match Arc::get_mut(&mut self.0) {
            Some(data) => {
                data.all_occurrences = enabled;
                true
            }
            None => self.0.all_occurrences == enabled,
        }
    }

    pub(crate) fn highlights_all_occurrences(&self) -> bool {
        self.0.all_occurrences
    }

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
    pub fn edge_count(&self) -> usize {
        self.0.terms.iter().map(|term| term.graph.edges.len()).sum()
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

    pub(crate) fn scoring_order(&self) -> &[usize] {
        &self.0.scoring_order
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
    scoring_order: Vec<usize>,
    dictionary_generation: u64,
    limits: QueryLimits,
    limitations: Vec<Limitation>,
    input_state: QueryInputState,
    all_occurrences: bool,
}

#[derive(Debug)]
pub(crate) struct TermProgram {
    pub original: String,
    pub normalized: Arc<str>,
    pub graph: QueryGraph,
    pub source: Range<usize>,
    pub match_kind: TermMatch,
    pub key_ascii_literal_only: bool,
}

impl TermProgram {
    fn scoring_order_key(&self, input_index: usize) -> (u8, Reverse<usize>, usize, usize) {
        let matcher_cost = if self.match_kind == TermMatch::Contiguous {
            0
        } else if self.graph.single_path().is_some() {
            1
        } else {
            2
        };
        (
            matcher_cost,
            Reverse(self.normalized.chars().count()),
            self.graph.states.len(),
            input_index,
        )
    }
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
        let reason = match self.reason {
            TransformationReason::ConsonantAbbreviation => 1,
            TransformationReason::Typo => 2,
            _ => 0,
        };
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
    /// Every accepted path contains all characters of at least one mask.
    required_masks: Box<[u128]>,
    longest_path_chars: usize,
    max_interpretation_cost: u32,
    alphabet: Option<Box<Alphabet>>,
}

/// Larger graphs get no mask filter and no compact alignment tables.
const COMPACT_STATE_LIMIT: usize = 512;
const REQUIRED_MASK_LIMIT: usize = 8;
/// Marks an ASCII character without an outgoing edge.
const NO_CHARACTER: u8 = u8::MAX;

/// For each character of a graph, the bitset of states it can be matched from.
#[derive(Debug)]
pub(crate) struct Alphabet {
    ascii: [u8; 128],
    other: Box<[(char, u8)]>,
    sources: Box<[u64]>,
    words: usize,
}

impl Alphabet {
    pub(crate) fn sources(&self, ch: char) -> Option<&[u64]> {
        let index = if ch.is_ascii() {
            Some(self.ascii[ch as usize]).filter(|&index| index != NO_CHARACTER)?
        } else {
            let found = self.other.binary_search_by_key(&ch, |&(known, _)| known);
            self.other[found.ok()?].1
        };
        let start = usize::from(index) * self.words;
        Some(&self.sources[start..start + self.words])
    }
}

fn insert_minimal_mask(masks: &mut Vec<u128>, mask: u128) {
    if masks.iter().any(|&known| known & !mask == 0) {
        return;
    }
    masks.retain(|&known| mask & !known != 0);
    masks.push(mask);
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
        let mut graph = QueryGraph {
            states,
            edges,
            single_path,
            required_masks: Box::default(),
            longest_path_chars: 0,
            max_interpretation_cost: 0,
            alphabet: None,
        };
        graph.index();
        graph
    }
}

impl QueryGraph {
    /// Attach a typed mixed-input route to the literal graph. Rule choices
    /// share both their local prefixes and the next segment boundary, so the
    /// number of states depends on alternatives, not complete path count.
    fn append_shared_kana_segments(
        &mut self,
        segments: &[Vec<&str>],
        limits: QueryLimits,
    ) -> Result<(), BuildLimit> {
        struct Node {
            edges: Vec<Edge>,
            accepting: Option<Interpretation>,
        }
        let mut nodes = (0..self.states.len())
            .map(|index| Node {
                edges: self.outgoing(index).to_vec(),
                accepting: self.states[index].accepting,
            })
            .collect::<Vec<_>>();
        let mut edge_count = self.edges.len();
        let mut start = 0usize;
        for alternatives in segments {
            debug_assert!(!alternatives.is_empty());
            let mut prefixes = BTreeMap::<(usize, char), usize>::new();
            let mut finals = BTreeSet::<(usize, char)>::new();
            for alternative in alternatives {
                debug_assert!(!alternative.is_empty());
                let mut from = start;
                let mut characters = alternative.chars().peekable();
                while let Some(ch) = characters.next() {
                    if characters.peek().is_none() {
                        finals.insert((from, ch));
                        break;
                    }
                    let to = if let Some(&to) = prefixes.get(&(from, ch)) {
                        to
                    } else {
                        if nodes.len() == limits.max_states_per_term {
                            return Err(BuildLimit::States(nodes.len() + 1));
                        }
                        if edge_count == limits.max_edges_per_term {
                            return Err(BuildLimit::Edges(edge_count + 1));
                        }
                        let to = nodes.len();
                        nodes.push(Node {
                            edges: Vec::new(),
                            accepting: None,
                        });
                        nodes[from].edges.push(Edge { ch, to });
                        edge_count += 1;
                        prefixes.insert((from, ch), to);
                        to
                    };
                    from = to;
                }
            }
            if nodes.len() == limits.max_states_per_term {
                return Err(BuildLimit::States(nodes.len() + 1));
            }
            let sink = nodes.len();
            nodes.push(Node {
                edges: Vec::new(),
                accepting: None,
            });
            for (from, ch) in finals {
                if edge_count == limits.max_edges_per_term {
                    return Err(BuildLimit::Edges(edge_count + 1));
                }
                nodes[from].edges.push(Edge { ch, to: sink });
                edge_count += 1;
            }
            start = sink;
        }
        nodes[start].accepting = Some(Interpretation {
            kind: InterpretationKind::Kana,
            cost: 0,
            reason: TransformationReason::Kana,
        });
        let mut states = Vec::with_capacity(nodes.len());
        let mut edges = Vec::with_capacity(edge_count);
        for mut node in nodes {
            node.edges.sort_unstable_by_key(|edge| (edge.ch, edge.to));
            let first_edge = edges.len();
            edges.extend(node.edges);
            states.push(State {
                first_edge,
                edge_count: edges.len() - first_edge,
                accepting: node.accepting,
            });
        }
        self.states = states;
        self.edges = edges;
        self.single_path = None;
        debug_assert!(self.is_acyclic_and_reachable());
        self.index();
        Ok(())
    }

    /// Attach one or more labelled expansion DAGs at the query root. Each
    /// dictionary value becomes a local labelled edge; split combinations stay
    /// shared at lattice states and are never materialized as complete strings.
    fn append_shared_expansions(
        &mut self,
        expansions: &[SharedExpansion],
        prefix_cost: u32,
        limits: QueryLimits,
    ) -> Result<(), BuildLimit> {
        if expansions.is_empty() {
            return Ok(());
        }

        #[derive(Default)]
        struct Node {
            edges: Vec<Edge>,
            accepting: Option<Interpretation>,
        }

        let mut nodes = self
            .states
            .iter()
            .enumerate()
            .map(|(index, state)| Node {
                edges: self.outgoing(index).to_vec(),
                accepting: state.accepting,
            })
            .collect::<Vec<_>>();
        let mut known_edges = nodes
            .iter()
            .enumerate()
            .flat_map(|(from, node)| node.edges.iter().map(move |edge| (from, edge.ch, edge.to)))
            .collect::<BTreeSet<_>>();
        let mut edge_count = known_edges.len();

        for expansion in expansions {
            if expansion.states.is_empty() {
                continue;
            }
            let mut state_map = vec![0usize; expansion.states.len()];
            for (shared_index, shared) in expansion.states.iter().enumerate().skip(1) {
                if nodes.len() >= limits.max_states_per_term {
                    return Err(BuildLimit::States(nodes.len() + 1));
                }
                let accepting = shared.accepting.map(|accepting| Interpretation {
                    kind: accepting.kind,
                    cost: accepting.cost.saturating_add(
                        if accepting.kind == InterpretationKind::DictionaryPrefix {
                            prefix_cost
                        } else {
                            0
                        },
                    ),
                    reason: accepting
                        .reason
                        .unwrap_or_else(|| default_reason(accepting.kind)),
                });
                state_map[shared_index] = nodes.len();
                nodes.push(Node {
                    edges: Vec::new(),
                    accepting,
                });
            }

            for (shared_from, shared) in expansion.states.iter().enumerate() {
                let root_from = state_map[shared_from];
                let mut prefixes = BTreeMap::<(usize, char), usize>::new();
                for labelled in &shared.edges {
                    debug_assert!(labelled.to < state_map.len());
                    let target = state_map[labelled.to];
                    let mut from = root_from;
                    let mut characters = labelled.text.chars().peekable();
                    while let Some(ch) = characters.next() {
                        if characters.peek().is_none() {
                            if known_edges.insert((from, ch, target)) {
                                if edge_count >= limits.max_edges_per_term {
                                    return Err(BuildLimit::Edges(edge_count + 1));
                                }
                                nodes[from].edges.push(Edge { ch, to: target });
                                edge_count += 1;
                            }
                            break;
                        }
                        let next = if let Some(&known) = prefixes.get(&(from, ch)) {
                            known
                        } else {
                            if nodes.len() >= limits.max_states_per_term {
                                return Err(BuildLimit::States(nodes.len() + 1));
                            }
                            let next = nodes.len();
                            nodes.push(Node::default());
                            if known_edges.insert((from, ch, next)) {
                                if edge_count >= limits.max_edges_per_term {
                                    return Err(BuildLimit::Edges(edge_count + 1));
                                }
                                nodes[from].edges.push(Edge { ch, to: next });
                                edge_count += 1;
                            }
                            prefixes.insert((from, ch), next);
                            next
                        };
                        from = next;
                    }
                }
            }
        }

        let mut indegree = vec![0usize; nodes.len()];
        for node in &nodes {
            for edge in &node.edges {
                indegree[edge.to] = indegree[edge.to].saturating_add(1);
            }
        }
        let mut ready = indegree
            .iter()
            .enumerate()
            .filter_map(|(index, &degree)| (degree == 0).then_some(index))
            .collect::<BTreeSet<_>>();
        let mut order = Vec::with_capacity(nodes.len());
        while let Some(index) = ready.pop_first() {
            order.push(index);
            for edge in &nodes[index].edges {
                indegree[edge.to] -= 1;
                if indegree[edge.to] == 0 {
                    ready.insert(edge.to);
                }
            }
        }
        debug_assert_eq!(order.len(), nodes.len());
        if order.len() != nodes.len() {
            return Err(BuildLimit::States(nodes.len()));
        }

        let mut remap = vec![usize::MAX; nodes.len()];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = new;
        }
        let mut states = Vec::with_capacity(nodes.len());
        let mut edges = Vec::with_capacity(edge_count);
        for old in order {
            let mut outgoing = std::mem::take(&mut nodes[old].edges);
            for edge in &mut outgoing {
                edge.to = remap[edge.to];
            }
            outgoing.sort_unstable_by_key(|edge| (edge.ch, edge.to));
            let first_edge = edges.len();
            edges.extend(outgoing);
            states.push(State {
                first_edge,
                edge_count: edges.len() - first_edge,
                accepting: nodes[old].accepting,
            });
        }
        self.states = states;
        self.edges = edges;
        self.single_path = None;
        debug_assert!(self.is_acyclic_and_reachable());
        self.index();
        Ok(())
    }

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

    /// False only when no accepted path can be found in a text with this
    /// character mask.
    pub(crate) fn may_match(&self, candidate_mask: u128) -> bool {
        self.required_masks
            .iter()
            .any(|&required| required & !candidate_mask == 0)
    }

    pub(crate) fn longest_path_chars(&self) -> usize {
        self.longest_path_chars
    }

    pub(crate) fn max_interpretation_cost(&self) -> u32 {
        self.max_interpretation_cost
    }

    pub(crate) fn alphabet(&self) -> Option<&Alphabet> {
        self.alphabet.as_deref()
    }

    /// Rebuilds everything derived from states and edges. Edges must lead to
    /// higher state indices.
    fn index(&mut self) {
        let mut longest = vec![None::<usize>; self.states.len()];
        for state in (0..self.states.len()).rev() {
            let onward = self
                .outgoing(state)
                .iter()
                .filter_map(|edge| longest[edge.to].map(|length| length + 1))
                .max();
            longest[state] = onward.max(self.states[state].accepting.map(|_| 0));
        }
        self.longest_path_chars = longest.first().copied().flatten().unwrap_or(0);
        self.max_interpretation_cost = self
            .states
            .iter()
            .filter_map(|state| state.accepting.map(|accepted| accepted.cost))
            .max()
            .unwrap_or(0);
        self.required_masks = self.build_required_masks();
        self.alphabet = self.build_alphabet();
    }

    fn build_required_masks(&self) -> Box<[u128]> {
        if self.states.len() > COMPACT_STATE_LIMIT {
            return Box::new([0]);
        }
        let mut masks = vec![Vec::<u128>::new(); self.states.len()];
        for state in (0..self.states.len()).rev() {
            let mut own = Vec::new();
            if self.states[state].accepting.is_some() {
                own.push(0);
            }
            for edge in self.outgoing(state) {
                for &mask in &masks[edge.to] {
                    insert_minimal_mask(&mut own, char_bit(edge.ch) | mask);
                }
            }
            // Intersecting two masks keeps the condition necessary.
            while own.len() > REQUIRED_MASK_LIMIT {
                let Some(last) = own.pop() else { break };
                let Some(closest) =
                    (0..own.len()).max_by_key(|&index| (own[index] & last).count_ones())
                else {
                    break;
                };
                let merged = own.swap_remove(closest) & last;
                insert_minimal_mask(&mut own, merged);
            }
            masks[state] = own;
        }
        masks.into_iter().next().unwrap_or_default().into()
    }

    fn build_alphabet(&self) -> Option<Box<Alphabet>> {
        if self.states.len() > COMPACT_STATE_LIMIT {
            return None;
        }
        let characters = self
            .edges
            .iter()
            .map(|edge| edge.ch)
            .collect::<BTreeSet<_>>();
        if characters.len() > usize::from(NO_CHARACTER) - 1 {
            return None;
        }
        let words = self.states.len().div_ceil(64);
        let mut ascii = [NO_CHARACTER; 128];
        let mut other = Vec::new();
        for (index, &ch) in (0u8..).zip(&characters) {
            if ch.is_ascii() {
                ascii[ch as usize] = index;
            } else {
                other.push((ch, index));
            }
        }
        let mut alphabet = Alphabet {
            ascii,
            other: other.into(),
            sources: vec![0; characters.len() * words].into(),
            words,
        };
        for (index, &ch) in characters.iter().enumerate() {
            for state in 0..self.states.len() {
                if self.outgoing(state).iter().any(|edge| edge.ch == ch) {
                    alphabet.sources[index * words + state / 64] |= 1 << (state % 64);
                }
            }
        }
        Some(Box::new(alphabet))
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
    use crate::align::{ScoreScratch, score};
    use crate::input_typo::TypoExpanding;
    use crate::japanese::{RomanKanaExpander, StaticExpander};
    use crate::normalize::prepare;
    use crate::romaji::RomajiTableBuilder;

    #[test]
    fn shared_mixed_rule_graph_reaches_a_path_lost_by_one_best_and_bounded_n_best() {
        let term = "xxxxxxx今xxxxxxx";
        let target = format!("{}今{}", "い".repeat(7), "い".repeat(7));
        let first = format!("{}今{}", "あ".repeat(7), "あ".repeat(7));
        let one_best =
            QueryCompiler::new(StaticExpander::new().with(term, first, InterpretationKind::Kana))
                .compile_single(term)
                .expect("one-best graph");
        let mut n_best = StaticExpander::new();
        for bits in 0..128 {
            let mut path = String::new();
            for bit in 0..14 {
                if bit == 7 {
                    path.push('今');
                }
                path.push(if bits & (1 << bit) == 0 { 'あ' } else { 'い' });
            }
            n_best = n_best.with(term, path, InterpretationKind::Kana);
        }
        let bounded = QueryCompiler::new(n_best)
            .compile_single(term)
            .expect("128-best graph");
        let table = RomajiTableBuilder::empty()
            .add("x", ["あ", "い"])
            .build()
            .expect("ambiguous rule");
        let shared = QueryCompiler::new(RomanKanaExpander::with_table(table.clone()))
            .limits(QueryLimits {
                max_expansions_per_term: 1,
                ..QueryLimits::default()
            })
            .compile_single(term)
            .expect("shared mixed graph stays under the path cap");
        let wrapped = QueryCompiler::new(TypoExpanding::new(RomanKanaExpander::with_table(table)))
            .limits(QueryLimits {
                max_expansions_per_term: 1,
                ..QueryLimits::default()
            })
            .compile_single(term)
            .expect("wrapped expander must forward the shared path contract");
        let candidate = prepare(target, Normalization::default());
        let mut scratch = ScoreScratch::default();
        let matching_cost = |program: &QueryProgram, scratch: &mut ScoreScratch| {
            score(
                scratch,
                &program.terms()[0].graph,
                &candidate,
                AlignmentCosts::default(),
                QueryLimits::default().max_dp_cells,
            )
            .expect("alignment budget")
        };
        assert_eq!(matching_cost(&one_best, &mut scratch), None);
        assert_eq!(matching_cost(&bounded, &mut scratch), None);
        assert_eq!(matching_cost(&shared, &mut scratch), Some(0));
        assert_eq!(matching_cost(&wrapped, &mut scratch), Some(0));
        assert!(shared.terms()[0].graph.states.len() < 64);
        assert!(shared.terms()[0].graph.edges.len() < 64);
        assert_eq!(
            shared.terms()[0].graph.states.len(),
            wrapped.terms()[0].graph.states.len()
        );
        assert!(bounded.terms()[0].graph.states.len() > shared.terms()[0].graph.states.len());
    }

    #[test]
    fn shared_mixed_rule_graph_keeps_overlapping_option_prefixes_distinct() {
        let table = RomajiTableBuilder::empty()
            .add("x", ["し", "しゃ"])
            .build()
            .expect("overlapping output options");
        let program = QueryCompiler::new(RomanKanaExpander::with_table(table))
            .compile_single("xxx今xxx")
            .expect("shared graph");
        let graph = &program.terms()[0].graph;
        for target in ["ししし今ししし", "しゃしゃしゃ今ししし"] {
            let candidate = prepare(target.to_owned(), Normalization::default());
            assert_eq!(
                score(
                    &mut ScoreScratch::default(),
                    graph,
                    &candidate,
                    AlignmentCosts::default(),
                    QueryLimits::default().max_dp_cells,
                )
                .expect("alignment"),
                Some(0)
            );
        }
        assert!(graph.is_acyclic_and_reachable());
    }

    #[test]
    #[ignore = "manual release-profile query graph and aligner comparison"]
    fn shared_mixed_rule_graph_release_probe() {
        use std::hint::black_box;
        use std::time::Instant;

        let term = "xxxxxxx今xxxxxxx";
        let candidate = prepare(
            format!("{}今{}", "い".repeat(7), "い".repeat(7)),
            Normalization::default(),
        );
        let first = format!("{}今{}", "あ".repeat(7), "あ".repeat(7));
        let head_candidate = prepare(first.clone(), Normalization::default());
        let mut n_best = StaticExpander::new();
        for bits in 0..128 {
            let mut path = String::new();
            for bit in 0..14 {
                if bit == 7 {
                    path.push('今');
                }
                path.push(if bits & (1 << bit) == 0 { 'あ' } else { 'い' });
            }
            n_best = n_best.with(term, path, InterpretationKind::Kana);
        }
        let table = RomajiTableBuilder::empty()
            .add("x", ["あ", "い"])
            .build()
            .expect("ambiguous rule");
        let cases = [
            (
                "one-best",
                QueryCompiler::new(StaticExpander::new().with(
                    term,
                    first,
                    InterpretationKind::Kana,
                )),
            ),
            ("n-best-128", QueryCompiler::new(n_best)),
            (
                "shared-dag",
                QueryCompiler::new(RomanKanaExpander::with_table(table)),
            ),
        ];
        let p95 = |samples: &mut Vec<u128>| {
            samples.sort_unstable();
            samples[(samples.len() * 95).div_ceil(100) - 1]
        };
        for (name, compiler) in cases {
            let program = compiler.compile_single(term).expect("compile");
            let graph = &program.terms()[0].graph;
            let mut build_times = Vec::with_capacity(500);
            for _ in 0..500 {
                let started = Instant::now();
                let built = compiler.compile_single(term).expect("compile again");
                build_times.push(started.elapsed().as_nanos());
                black_box(built);
            }
            let mut scratch = ScoreScratch::default();
            let mut measure_alignment = |candidate: &crate::normalize::PreparedText| {
                let mut times = Vec::with_capacity(2_000);
                for _ in 0..2_000 {
                    let started = Instant::now();
                    let reached = score(
                        &mut scratch,
                        graph,
                        candidate,
                        AlignmentCosts::default(),
                        QueryLimits::default().max_dp_cells,
                    )
                    .expect("alignment")
                    .is_some();
                    times.push(started.elapsed().as_nanos());
                    black_box(reached);
                }
                let reached = score(
                    &mut scratch,
                    graph,
                    candidate,
                    AlignmentCosts::default(),
                    QueryLimits::default().max_dp_cells,
                )
                .expect("alignment")
                .is_some();
                (reached, p95(&mut times))
            };
            let (head_reached, head_align_p95) = measure_alignment(&head_candidate);
            let (tail_reached, tail_align_p95) = measure_alignment(&candidate);
            println!(
                "q07_probe mode={name} states={} edges={} head_reached={head_reached} tail_reached={tail_reached} build_p95_ns={} align_head_p95_ns={head_align_p95} align_tail_p95_ns={tail_align_p95}",
                graph.states.len(),
                graph.edges.len(),
                p95(&mut build_times)
            );
        }
    }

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
        let quoted_n = QueryPlan::parse("'kan'").expect("closing quote after n");
        assert_eq!(quoted_n.terms()[0].text(), "kan");
        assert_eq!(quoted_n.terms()[0].match_kind(), TermMatch::Contiguous);
        assert_eq!(&query[plan.terms()[1].source().clone()], "\"bar baz\"");
        assert_eq!(&query[plan.terms()[2].source().clone()], "a\\ b");
    }

    #[test]
    fn ime_n_apostrophe_is_an_input_key_without_changing_explicit_quotes() {
        let plan = QueryPlan::parse("kan'i kani 'kan'i'").expect("IME and quoted terms");
        assert_eq!(
            plan.terms().iter().map(QueryTerm::text).collect::<Vec<_>>(),
            ["kan'i", "kani", "kan'i"]
        );
        assert_eq!(plan.terms()[0].match_kind(), TermMatch::Fuzzy);
        assert_eq!(plan.terms()[1].match_kind(), TermMatch::Fuzzy);
        assert_eq!(plan.terms()[2].match_kind(), TermMatch::Contiguous);
        let pending = QueryPlan::parse_incremental("kan'").expect("IME key prefix");
        assert_eq!(pending.state(), QueryInputState::Complete);
        assert_eq!(pending.terms()[0].text(), "kan'");
        assert_eq!(pending.terms()[0].match_kind(), TermMatch::Fuzzy);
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
        let long_mark = QueryPlan::parse("- bi-ru v1-2").expect("IME long mark key");
        assert_eq!(long_mark.terms()[0].match_kind(), TermMatch::Fuzzy);
        assert_eq!(long_mark.terms()[1].match_kind(), TermMatch::Fuzzy);
        assert_eq!(long_mark.terms()[2].match_kind(), TermMatch::Contiguous);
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
    fn mask_filter_admits_every_accepted_path_and_rejects_foreign_text() {
        let mut expander = StaticExpander::new();
        for reading in [
            "かな", "漢字", "abc", "def", "ghi", "jkl", "mno", "pqr", "stu", "vwx", "東京", "大阪",
        ] {
            expander = expander.with("zz", reading, InterpretationKind::DictionaryExact);
        }
        let program = QueryCompiler::new(expander).compile("zz").expect("compile");
        let graph = &program.terms()[0].graph;
        let mask = |text: &str| prepare(text.to_owned(), Normalization::default()).char_mask;
        for path in [
            "zz", "かな", "漢字", "abc", "def", "ghi", "jkl", "mno", "pqr", "stu", "vwx", "東京",
            "大阪",
        ] {
            assert!(graph.may_match(mask(path)), "{path}");
        }

        let literal = QueryCompiler::literal_only()
            .compile("東京")
            .expect("compile");
        let graph = &literal.terms()[0].graph;
        assert!(graph.may_match(mask("京と東")));
        assert!(!graph.may_match(mask("abc")));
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
