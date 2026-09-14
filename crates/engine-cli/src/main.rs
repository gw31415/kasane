use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use kasane_engine::{
    ApplyAck, Batch, CompileError, Coverage, Engine, EngineConfig, EngineError, Expansion,
    ExpansionError, Item, JapaneseExpander, LiteralOnly, PendingQuery as EnginePendingQuery,
    QueryRevision, ReplaceMode, ReplaceSession, RustMigemo, SearchResult, Snapshot, Source,
    SourceState,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};

const PROTOCOL_VERSION: u64 = 1;
const DEFAULT_SOURCE: &str = "stdin";
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

const HELP: &str = r#"kasane - validation CLI for kasane-engine

Usage:
  kasane --literal-only [--query QUERY]
  kasane --dictionary PATH [--query QUERY]
  kasane --ndjson (--literal-only | --dictionary PATH)

Line mode:
  Each input line becomes an Item in the `stdin` source.  Its key is the
  zero-based line sequence and its `title` field is the complete line.
  With --query, every input line is an item and QUERY is searched.
  Without --query, the final input line is consumed as the query; all prior
  lines are items.  Matching title values are written to stdout, one per line.

NDJSON mode:
  Read one version=1 JSON request per line and write one JSON response per
  request.  Malformed requests produce a structured error and processing
  continues.  The supported request types are create_source, upsert, remove,
  batch, query, source_state, begin_replace, replace_upsert, commit_replace,
  abort_replace, snapshot, and shutdown.  See the source for accepted aliases.
  A query response is the latest snapshot and may have partial coverage; while
  a query is active, newer snapshots are emitted with a null request_id.
  End-of-input drains the active query to complete coverage.  shutdown returns
  immediately after its acknowledgement, even when stdin remains open.

Japanese expansion:
  --literal-only explicitly disables Japanese expansion. --dictionary loads
  the specified rustmigemo compact dictionary.
"#;

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    ndjson: bool,
    literal_only: bool,
    query: Option<String>,
    dictionary: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum ArgParse {
    Help,
    Run(CliOptions),
}

fn parse_args<I>(args: I) -> Result<ArgParse, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = CliOptions::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ArgParse::Help),
            "--ndjson" => options.ndjson = true,
            "--literal-only" => options.literal_only = true,
            "--dictionary" => {
                options.dictionary = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--dictionary requires a path".to_owned())?,
                ));
            }
            "--query" => {
                let query = args
                    .next()
                    .ok_or_else(|| "--query requires a value".to_owned())?;
                if query.starts_with('-') {
                    return Err("--query requires a value".to_owned());
                }
                options.query = Some(query);
            }
            unknown => return Err(format!("unknown argument `{unknown}`")),
        }
    }
    if options.ndjson && options.query.is_some() {
        return Err(
            "--query cannot be combined with --ndjson; send a query request instead".to_owned(),
        );
    }
    if options.literal_only && options.dictionary.is_some() {
        return Err("--literal-only cannot be combined with dictionary options".to_owned());
    }
    if !options.literal_only && options.dictionary.is_none() {
        return Err("select --literal-only or provide --dictionary".to_owned());
    }
    Ok(ArgParse::Run(options))
}

#[derive(Debug)]
enum CliExpander {
    Literal(LiteralOnly),
    Migemo(Box<RustMigemo>),
    #[cfg(test)]
    Blocking(BlockingExpander),
}

impl JapaneseExpander for CliExpander {
    fn expand(
        &self,
        term: &str,
        emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        match self {
            Self::Literal(expander) => expander.expand(term, emit),
            Self::Migemo(expander) => expander.expand(term, emit),
            #[cfg(test)]
            Self::Blocking(expander) => expander.expand(term, emit),
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Self::Literal(expander) => expander.generation(),
            Self::Migemo(expander) => expander.generation(),
            #[cfg(test)]
            Self::Blocking(expander) => expander.generation(),
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
struct BlockingExpander {
    entered: std::sync::Arc<std::sync::Barrier>,
    release: std::sync::Arc<std::sync::Barrier>,
    calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl JapaneseExpander for BlockingExpander {
    fn expand(
        &self,
        _term: &str,
        _emit: &mut dyn for<'expansion> FnMut(Expansion<'expansion>) -> bool,
    ) -> Result<(), ExpansionError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
            self.entered.wait();
            self.release.wait();
        }
        Ok(())
    }
}

fn load_expander(options: &CliOptions) -> Result<CliExpander, String> {
    let Some(dictionary) = &options.dictionary else {
        return Ok(CliExpander::Literal(LiteralOnly));
    };
    RustMigemo::load(dictionary)
        .map(Box::new)
        .map(CliExpander::Migemo)
        .map_err(|error| error.to_string())
}

#[derive(Debug)]
struct FieldSpec {
    id: String,
    values: Vec<String>,
}

#[derive(Debug)]
struct ItemSpec {
    key: String,
    fields: Vec<FieldSpec>,
    rank_hint: i64,
}

impl ItemSpec {
    fn into_item(self) -> Item {
        let mut item = Item::new(self.key).rank_hint(self.rank_hint);
        for field in self.fields {
            item = if field.values.len() == 1 {
                // Move the String into Item in the common single-valued case.
                let mut values = field.values;
                item.field(field.id, values.remove(0))
            } else {
                item.field_values(field.id, field.values)
            };
        }
        item
    }
}

#[derive(Debug)]
struct MutationSpec {
    operation: MutationOperation,
}

#[derive(Debug)]
enum MutationOperation {
    Upsert(ItemSpec),
    Remove(String),
}

#[derive(Debug)]
struct ReplacementEntry {
    session: ReplaceSession,
    source: String,
}

#[derive(Debug)]
struct App {
    engine: Engine,
    subscription: kasane_engine::Subscription,
    sources: HashMap<String, Source>,
    replacements: HashMap<String, ReplacementEntry>,
    next_replacement_handle: u64,
    stopped: bool,
    #[cfg(test)]
    query_dispatch_probe: Option<std::sync::Arc<QueryDispatchProbe>>,
}

impl App {
    fn new(expander: CliExpander) -> Result<Self, EngineError> {
        Self::with_config(EngineConfig::default(), expander)
    }

    fn with_config(config: EngineConfig, expander: CliExpander) -> Result<Self, EngineError> {
        let engine = Engine::new(config, expander)?;
        let subscription = engine.subscribe()?;
        Ok(Self {
            engine,
            subscription,
            sources: HashMap::new(),
            replacements: HashMap::new(),
            next_replacement_handle: 0,
            stopped: false,
            #[cfg(test)]
            query_dispatch_probe: None,
        })
    }

    fn ensure_source(&mut self, id: &str) -> Result<&Source, EngineError> {
        if !self.sources.contains_key(id) {
            let source = self.engine.create_source(id.to_owned())?;
            self.sources.insert(id.to_owned(), source);
        }
        Ok(self
            .sources
            .get(id)
            .expect("source was inserted immediately above"))
    }

    fn source(&self, id: &str) -> Result<&Source, CliFailure> {
        self.sources.get(id).ok_or_else(|| {
            CliFailure::new("unknown_source", format!("source `{id}` does not exist"))
        })
    }

    fn run_upsert(&mut self, source_name: &str, spec: ItemSpec) -> Result<ApplyAck, CliFailure> {
        let source = self.source(source_name)?.to_owned();
        source.upsert(spec.into_item()).map_err(CliFailure::engine)
    }

    fn run_remove(&mut self, source_name: &str, key: String) -> Result<ApplyAck, CliFailure> {
        let source = self.source(source_name)?.to_owned();
        source.remove(key).map_err(CliFailure::engine)
    }

    fn run_batch(
        &mut self,
        source_name: &str,
        mutations: Vec<MutationSpec>,
    ) -> Result<ApplyAck, CliFailure> {
        if mutations.is_empty() {
            return Err(CliFailure::new("empty_batch", "batch has no mutations"));
        }
        let source = self.source(source_name)?.to_owned();
        let mut batch = Batch::new();
        for mutation in mutations {
            match mutation.operation {
                MutationOperation::Upsert(spec) => {
                    batch = batch.upsert(spec.into_item());
                }
                MutationOperation::Remove(key) => {
                    batch = batch.remove(key);
                }
            }
        }
        source.apply_batch(batch).map_err(CliFailure::engine)
    }

    fn run_begin_replace(
        &mut self,
        source_name: &str,
        mode: ReplaceMode,
        requested_handle: Option<String>,
    ) -> Result<(String, u64), CliFailure> {
        let source = self.source(source_name)?.to_owned();
        let handle = if let Some(handle) = requested_handle {
            if handle.is_empty() {
                return Err(CliFailure::new(
                    "invalid_session",
                    "replacement session handle cannot be empty",
                ));
            }
            handle
        } else {
            self.next_replacement_handle = self.next_replacement_handle.wrapping_add(1);
            format!("replace-{}", self.next_replacement_handle)
        };
        if self.replacements.contains_key(&handle) {
            return Err(CliFailure::new(
                "session_exists",
                format!("replacement session `{handle}` already exists"),
            ));
        }
        let session = source.begin_replace(mode).map_err(CliFailure::engine)?;
        self.replacements.insert(
            handle.clone(),
            ReplacementEntry {
                session,
                source: source_name.to_owned(),
            },
        );
        let epoch = source.producer().epoch().get();
        Ok((handle, epoch))
    }

    fn run_replace_upsert(&mut self, handle: &str, spec: ItemSpec) -> Result<ApplyAck, CliFailure> {
        let entry = self.replacements.get_mut(handle).ok_or_else(|| {
            CliFailure::new(
                "unknown_session",
                format!("replacement session `{handle}` does not exist"),
            )
        })?;
        entry
            .session
            .upsert(spec.into_item())
            .map_err(CliFailure::engine)
    }

    fn run_replace_remove(&mut self, handle: &str, key: &str) -> Result<ApplyAck, CliFailure> {
        let entry = self.replacements.get_mut(handle).ok_or_else(|| {
            CliFailure::new(
                "unknown_session",
                format!("replacement session `{handle}` does not exist"),
            )
        })?;
        entry.session.remove(key).map_err(CliFailure::engine)
    }

    fn run_commit_replace(&mut self, handle: &str) -> Result<ApplyAck, CliFailure> {
        let entry = self.replacements.remove(handle).ok_or_else(|| {
            CliFailure::new(
                "unknown_session",
                format!("replacement session `{handle}` does not exist"),
            )
        })?;
        entry.session.commit().map_err(CliFailure::engine)
    }

    fn run_abort_replace(&mut self, handle: &str) -> Result<u64, CliFailure> {
        let entry = self.replacements.remove(handle).ok_or_else(|| {
            CliFailure::new(
                "unknown_session",
                format!("replacement session `{handle}` does not exist"),
            )
        })?;
        entry
            .session
            .abort()
            .map(|revision| revision.get())
            .map_err(CliFailure::engine)
    }

    fn set_source_state(
        &mut self,
        source_name: &str,
        state: SourceState,
    ) -> Result<u64, CliFailure> {
        let source = self.source(source_name)?.to_owned();
        let failed = matches!(&state, SourceState::Failed(_));
        let revision = source.set_state(state).map_err(CliFailure::engine)?;
        if failed {
            // The store ends any replacement on failure. Drop local handles
            // too, so later requests cannot address stale state.
            self.replacements
                .retain(|_, entry| entry.source != source_name);
        }
        Ok(revision.get())
    }

    fn start_query(
        &mut self,
        query: String,
        single_term: bool,
    ) -> Result<QueryRevision, CliFailure> {
        if single_term {
            self.engine
                .set_single_term(query)
                .map_err(CliFailure::engine)
        } else {
            self.engine.set_query(query).map_err(CliFailure::engine)
        }
    }

    fn set_query(&mut self, query: String, single_term: bool) -> Result<Snapshot, CliFailure> {
        let revision = self.start_query(query, single_term)?;
        self.wait_for_complete(revision)
    }

    fn wait_for_complete(
        &self,
        revision: kasane_engine::QueryRevision,
    ) -> Result<Snapshot, CliFailure> {
        let deadline = Instant::now() + SEARCH_TIMEOUT;
        loop {
            let snapshot = self.engine.latest_snapshot().map_err(CliFailure::engine)?;
            if snapshot.query_revision() == revision && snapshot.coverage() == Coverage::Complete {
                return Ok(snapshot);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(CliFailure::new(
                    "search_timeout",
                    "search did not reach complete coverage before the timeout",
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let timeout = remaining.min(POLL_INTERVAL);
            self.subscription
                .recv_timeout(timeout)
                .map_err(CliFailure::engine)?;
        }
    }

    fn latest_snapshot(&self) -> Result<Snapshot, CliFailure> {
        self.engine.latest_snapshot().map_err(CliFailure::engine)
    }

    fn shutdown(&mut self) -> Result<(), CliFailure> {
        if self.stopped {
            return Ok(());
        }
        self.engine.shutdown().map_err(CliFailure::engine)?;
        self.stopped = true;
        Ok(())
    }

    fn response_for(&mut self, mut request: Request, request_id: Option<Value>) -> Processing {
        let kind = match request.kind.take() {
            Some(kind) => kind,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_type",
                    "request requires a string `type`",
                ));
            }
        };
        if request.version != Some(PROTOCOL_VERSION) {
            let message = match request.version {
                Some(version) => {
                    format!("unsupported protocol version {version}; expected {PROTOCOL_VERSION}")
                }
                None => format!("request requires version={PROTOCOL_VERSION}"),
            };
            return Processing::response(error_response(request_id, "invalid_version", message));
        }

        if kind == "query" {
            return self.handle_query(request, request_id);
        }

        match kind.as_str() {
            "create_source" => self.handle_create_source(request, request_id),
            "upsert" => self.handle_upsert(request, request_id),
            "remove" => self.handle_remove(request, request_id),
            "batch" => self.handle_batch(request, request_id),
            "source_state" => self.handle_source_state(request, request_id),
            "begin_replace" => self.handle_begin_replace(request, request_id),
            "replace_upsert" => self.handle_replace_upsert(request, request_id),
            "replace_remove" => self.handle_replace_remove(request, request_id),
            "commit_replace" => self.handle_commit_replace(request, request_id),
            "abort_replace" => self.handle_abort_replace(request, request_id),
            "snapshot" => self.handle_snapshot(request_id),
            "shutdown" => self.handle_shutdown(request_id),
            _ => Processing::response(error_response(
                request_id,
                "unknown_type",
                format!("unsupported request type `{kind}`"),
            )),
        }
    }

    fn handle_create_source(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source, source_id, ..
        } = request;
        let source_name = match required_source_for_create(source.as_deref(), source_id.as_deref())
        {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        if self.sources.contains_key(source_name) {
            return Processing::response(error_response(
                request_id,
                "create_source_failed",
                format!("source `{source_name}` already exists"),
            ));
        }
        match self.engine.create_source(source_name.to_owned()) {
            Ok(source) => {
                let epoch = source.producer().epoch().get();
                self.sources.insert(source_name.to_owned(), source);
                Processing::response(ack_response(
                    request_id,
                    "create_source",
                    json!({"source": source_name, "epoch": epoch}),
                ))
            }
            Err(error) => Processing::response(error_response_from_failure(
                request_id,
                CliFailure::engine(error),
            )),
        }
    }

    fn handle_upsert(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source,
            source_id,
            key,
            item,
            fields,
            title,
            rank_hint,
            ..
        } = request;
        let source_name = match source_name(source.as_deref(), source_id.as_deref()) {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let spec = match item_spec(item, key, fields, title, rank_hint) {
            Ok(spec) => spec,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        match self.run_upsert(source_name, spec) {
            Ok(ack) => {
                Processing::response(ack_response(request_id, "upsert", store_ack_details(ack)))
            }
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_remove(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source,
            source_id,
            key,
            ..
        } = request;
        let source_name = match source_name(source.as_deref(), source_id.as_deref()) {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let key = match key {
            Some(key) => key,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_key",
                    "request requires `key`",
                ));
            }
        };
        match self.run_remove(source_name, key) {
            Ok(ack) => {
                Processing::response(ack_response(request_id, "remove", store_ack_details(ack)))
            }
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_batch(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source,
            source_id,
            mutations,
            items,
            ..
        } = request;
        let source_name = match source_name(source.as_deref(), source_id.as_deref()) {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let mutations = match mutation_specs(mutations, items) {
            Ok(mutations) => mutations,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let count = mutations.len();
        match self.run_batch(source_name, mutations) {
            Ok(ack) => Processing::response(ack_response(
                request_id,
                "batch",
                merge_details(store_ack_details(ack), json!({"count": count})),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_query(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let query = match request.query {
            Some(query) => query,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_query",
                    "request requires `query`",
                ));
            }
        };
        Processing::query(PendingQuery {
            request_id,
            query,
            single_term: request.single_term,
        })
    }

    fn handle_source_state(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source,
            source_id,
            state,
            message,
            ..
        } = request;
        let source_name = match source_name(source.as_deref(), source_id.as_deref()) {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let state = match source_state(state, message) {
            Ok(state) => state,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        match self.set_source_state(source_name, state) {
            Ok(store) => Processing::response(ack_response(
                request_id,
                "source_state",
                json!({"source": source_name, "store": store}),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_begin_replace(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            source,
            source_id,
            mode,
            session,
            ..
        } = request;
        let source_name = match source_name(source.as_deref(), source_id.as_deref()) {
            Ok(source) => source,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let mode = match replace_mode(mode) {
            Ok(mode) => mode,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        match self.run_begin_replace(source_name, mode, session) {
            Ok((session, epoch)) => Processing::response(ack_response(
                request_id,
                "begin_replace",
                json!({
                    "source": source_name,
                    "session": session,
                    "mode": replace_mode_name(mode),
                    "epoch": epoch,
                }),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_replace_upsert(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request {
            session,
            item,
            key,
            fields,
            title,
            rank_hint,
            ..
        } = request;
        let handle = match session.as_deref() {
            Some(handle) => handle,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_session",
                    "request requires `session`",
                ));
            }
        };
        let spec = match item_spec(item, key, fields, title, rank_hint) {
            Ok(spec) => spec,
            Err(error) => {
                return Processing::response(error_response_from_failure(request_id, error));
            }
        };
        let key = spec.key.clone();
        match self.run_replace_upsert(handle, spec) {
            Ok(ack) => Processing::response(ack_response(
                request_id,
                "replace_upsert",
                merge_details(
                    store_ack_details(ack),
                    json!({"session": handle, "key": key}),
                ),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_replace_remove(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request { session, key, .. } = request;
        let handle = match session.as_deref() {
            Some(handle) => handle,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_session",
                    "request requires `session`",
                ));
            }
        };
        let key = match key {
            Some(key) => key,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_key",
                    "request requires `key`",
                ));
            }
        };
        match self.run_replace_remove(handle, &key) {
            Ok(ack) => Processing::response(ack_response(
                request_id,
                "replace_remove",
                merge_details(
                    store_ack_details(ack),
                    json!({"session": handle, "key": key}),
                ),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_commit_replace(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request { session, .. } = request;
        let handle = match session.as_deref() {
            Some(handle) => handle,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_session",
                    "request requires `session`",
                ));
            }
        };
        match self.run_commit_replace(handle) {
            Ok(ack) => Processing::response(ack_response(
                request_id,
                "commit_replace",
                merge_details(store_ack_details(ack), json!({"session": handle})),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_abort_replace(&mut self, request: Request, request_id: Option<Value>) -> Processing {
        let Request { session, .. } = request;
        let handle = match session.as_deref() {
            Some(handle) => handle,
            None => {
                return Processing::response(error_response(
                    request_id,
                    "missing_session",
                    "request requires `session`",
                ));
            }
        };
        match self.run_abort_replace(handle) {
            Ok(store) => Processing::response(ack_response(
                request_id,
                "abort_replace",
                merge_details(json!({"store": store}), json!({"session": handle})),
            )),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_snapshot(&mut self, request_id: Option<Value>) -> Processing {
        match self.latest_snapshot() {
            Ok(snapshot) => Processing::snapshot(snapshot, request_id),
            Err(error) => Processing::response(error_response_from_failure(request_id, error)),
        }
    }

    fn handle_shutdown(&mut self, request_id: Option<Value>) -> Processing {
        match self.shutdown() {
            Ok(()) => Processing::stop(ack_response(request_id, "shutdown", Value::Null)),
            Err(error) => Processing::stop(error_response_from_failure(request_id, error)),
        }
    }

    fn process_value(&mut self, mut value: Value) -> Processing {
        let request_id = value
            .as_object_mut()
            .and_then(|object| object.remove("request_id"));
        match serde_json::from_value::<Request>(value) {
            Ok(request) => self.response_for(request, request_id),
            Err(error) => Processing::response(error_response(
                request_id,
                "invalid_request",
                error.to_string(),
            )),
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.engine.shutdown();
            self.stopped = true;
        }
    }
}

#[derive(Debug)]
struct Processing {
    response: Option<OutboundResponse>,
    stop: bool,
    watch_snapshots: bool,
    query: Option<PendingQuery>,
}

#[derive(Debug)]
enum OutboundResponse {
    Json(Value),
    Snapshot {
        snapshot: Snapshot,
        request_id: Option<Value>,
    },
}

#[derive(Debug)]
struct PendingQuery {
    request_id: Option<Value>,
    query: String,
    single_term: bool,
}

impl Processing {
    fn response(response: Value) -> Self {
        Self {
            response: Some(OutboundResponse::Json(response)),
            stop: false,
            watch_snapshots: false,
            query: None,
        }
    }

    fn snapshot(snapshot: Snapshot, request_id: Option<Value>) -> Self {
        Self {
            response: Some(OutboundResponse::Snapshot {
                snapshot,
                request_id,
            }),
            stop: false,
            watch_snapshots: false,
            query: None,
        }
    }

    fn query(query: PendingQuery) -> Self {
        Self {
            response: None,
            stop: false,
            watch_snapshots: true,
            query: Some(query),
        }
    }

    fn stop(response: Value) -> Self {
        Self {
            response: Some(OutboundResponse::Json(response)),
            stop: true,
            watch_snapshots: false,
            query: None,
        }
    }
}

#[derive(Debug, Clone)]
struct CliFailure {
    code: String,
    message: String,
}

impl CliFailure {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    fn engine(error: EngineError) -> Self {
        Self::new("engine_error", error.to_string())
    }
}

impl Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, Deserialize)]
struct Request {
    version: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    source: Option<String>,
    #[serde(default)]
    #[serde(alias = "source_id")]
    source_id: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    item: Option<WireItem>,
    #[serde(default)]
    fields: Option<Value>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rank_hint: i64,
    #[serde(default)]
    mutations: Option<Vec<WireMutation>>,
    #[serde(default)]
    items: Option<Vec<WireItem>>,
    #[serde(default, alias = "term")]
    query: Option<String>,
    #[serde(default)]
    single_term: bool,
    #[serde(default)]
    state: Option<Value>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default, alias = "replace_session")]
    session: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireItem {
    key: String,
    #[serde(default)]
    fields: Option<Value>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rank_hint: i64,
}

#[derive(Debug, Deserialize)]
struct WireMutation {
    #[serde(default, alias = "type", alias = "operation")]
    op: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    item: Option<WireItem>,
    #[serde(default)]
    fields: Option<Value>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    rank_hint: i64,
    #[serde(default)]
    upsert: Option<WireItem>,
    #[serde(default)]
    remove: Option<Value>,
}

impl WireMutation {
    fn into_spec(self) -> Result<MutationSpec, CliFailure> {
        let Self {
            op,
            key,
            item,
            fields,
            title,
            rank_hint,
            upsert,
            remove,
        } = self;
        if let Some(item) = upsert {
            return Ok(MutationSpec {
                operation: MutationOperation::Upsert(item.into_spec()?),
            });
        }
        if let Some(remove) = remove {
            let key = match remove {
                Value::String(key) => key,
                _ => key.ok_or_else(|| {
                    CliFailure::new("invalid_remove", "remove mutation requires a string key")
                })?,
            };
            return Ok(MutationSpec {
                operation: MutationOperation::Remove(key),
            });
        }
        let op = op.as_deref().unwrap_or(if item.is_some() {
            "upsert"
        } else if key.is_some() && fields.is_none() && title.is_none() {
            "remove"
        } else {
            "upsert"
        });
        if op.eq_ignore_ascii_case("upsert") {
            let spec = if let Some(item) = item {
                item.into_spec()?
            } else {
                let key = key.ok_or_else(|| {
                    CliFailure::new("missing_key", "upsert mutation requires `key`")
                })?;
                fields_to_spec(key, fields, title, rank_hint)?
            };
            Ok(MutationSpec {
                operation: MutationOperation::Upsert(spec),
            })
        } else if op.eq_ignore_ascii_case("remove") {
            let key = key
                .ok_or_else(|| CliFailure::new("missing_key", "remove mutation requires `key`"))?;
            Ok(MutationSpec {
                operation: MutationOperation::Remove(key),
            })
        } else {
            Err(CliFailure::new(
                "invalid_mutation",
                format!("unsupported batch mutation `{op}`"),
            ))
        }
    }
}

fn source_name<'a>(
    source: Option<&'a str>,
    source_id: Option<&'a str>,
) -> Result<&'a str, CliFailure> {
    source
        .or(source_id)
        .ok_or_else(|| CliFailure::new("missing_source", "request requires `source`"))
}

fn required_source_for_create<'a>(
    source: Option<&'a str>,
    source_id: Option<&'a str>,
) -> Result<&'a str, CliFailure> {
    source_name(source, source_id)
}

fn item_spec(
    item: Option<WireItem>,
    key: Option<String>,
    fields: Option<Value>,
    title: Option<String>,
    rank_hint: i64,
) -> Result<ItemSpec, CliFailure> {
    if let Some(item) = item {
        return item.into_spec();
    }
    let key =
        key.ok_or_else(|| CliFailure::new("missing_key", "request requires `key` or `item.key`"))?;
    fields_to_spec(key, fields, title, rank_hint)
}

fn mutation_specs(
    mutations: Option<Vec<WireMutation>>,
    items: Option<Vec<WireItem>>,
) -> Result<Vec<MutationSpec>, CliFailure> {
    let mut output = Vec::new();
    if let Some(mutations) = mutations {
        output.reserve(mutations.len());
        for mutation in mutations {
            output.push(mutation.into_spec()?);
        }
    }
    if let Some(items) = items {
        output.reserve(items.len());
        for item in items {
            output.push(MutationSpec {
                operation: MutationOperation::Upsert(item.into_spec()?),
            });
        }
    }
    Ok(output)
}

fn replace_mode(mode: Option<String>) -> Result<ReplaceMode, CliFailure> {
    let mode = mode.as_deref().unwrap_or("atomic");
    if mode.eq_ignore_ascii_case("live") {
        Ok(ReplaceMode::Live)
    } else if mode.eq_ignore_ascii_case("atomic") {
        Ok(ReplaceMode::Atomic)
    } else {
        Err(CliFailure::new(
            "invalid_mode",
            format!("unsupported replacement mode `{mode}`"),
        ))
    }
}

fn source_state(state: Option<Value>, message: Option<String>) -> Result<SourceState, CliFailure> {
    let value =
        state.ok_or_else(|| CliFailure::new("missing_state", "request requires `state`"))?;
    match value {
        Value::String(state) => parse_source_state(&state, message),
        Value::Object(mut object) => {
            let kind = take_string(&mut object, &["kind", "state"])
                .ok_or_else(|| CliFailure::new("invalid_state", "state object requires `kind`"))?;
            let object_message = take_string(&mut object, &["message", "error"]);
            parse_source_state(&kind, object_message.or(message))
        }
        _ => Err(CliFailure::new(
            "invalid_state",
            "`state` must be `loading`, `ready`, or `failed`",
        )),
    }
}

impl WireItem {
    fn into_spec(self) -> Result<ItemSpec, CliFailure> {
        fields_to_spec(self.key, self.fields, self.title, self.rank_hint)
    }
}

fn fields_to_spec(
    key: String,
    fields: Option<Value>,
    title: Option<String>,
    rank_hint: i64,
) -> Result<ItemSpec, CliFailure> {
    let mut parsed = parse_fields(fields)?;
    if parsed.is_empty() {
        if let Some(title) = title {
            parsed.push(FieldSpec {
                id: "title".to_owned(),
                values: vec![title],
            });
        }
    }
    Ok(ItemSpec {
        key,
        fields: parsed,
        rank_hint,
    })
}

fn parse_fields(fields: Option<Value>) -> Result<Vec<FieldSpec>, CliFailure> {
    let Some(fields) = fields else {
        return Ok(Vec::new());
    };
    match fields {
        Value::Object(object) => object
            .into_iter()
            .map(|(id, value)| parse_field_value(id, value))
            .collect(),
        Value::Array(array) => array.into_iter().map(parse_field_object).collect(),
        Value::String(value) => Ok(vec![FieldSpec {
            id: "title".to_owned(),
            values: vec![value],
        }]),
        _ => Err(CliFailure::new(
            "invalid_fields",
            "`fields` must be an object, an array of field objects, or a string",
        )),
    }
}

fn parse_field_value(id: String, value: Value) -> Result<FieldSpec, CliFailure> {
    let values = match value {
        Value::String(value) => vec![value],
        Value::Array(values) => values
            .into_iter()
            .map(|value| {
                if let Value::String(value) = value {
                    Ok(value)
                } else {
                    Err(CliFailure::new(
                        "invalid_field_value",
                        "field values must be strings",
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(CliFailure::new(
                "invalid_field_value",
                format!("field `{id}` must contain a string or an array of strings"),
            ));
        }
    };
    Ok(FieldSpec { id, values })
}

fn parse_field_object(value: Value) -> Result<FieldSpec, CliFailure> {
    let Value::Object(mut object) = value else {
        return Err(CliFailure::new(
            "invalid_field",
            "array fields must contain field objects",
        ));
    };
    let id = take_string(&mut object, &["id", "field_id", "field", "name"])
        .ok_or_else(|| CliFailure::new("invalid_field", "field object requires `id`"))?;
    let value = take_value(&mut object, &["values", "value"])
        .ok_or_else(|| CliFailure::new("invalid_field", "field object requires `values`"))?;
    parse_field_value(id, value)
}

fn take_value(object: &mut Map<String, Value>, keys: &[&str]) -> Option<Value> {
    keys.iter().find_map(|key| object.remove(*key))
}

fn take_string(object: &mut Map<String, Value>, keys: &[&str]) -> Option<String> {
    match take_value(object, keys) {
        Some(Value::String(value)) => Some(value),
        _ => None,
    }
}

fn parse_source_state(state: &str, message: Option<String>) -> Result<SourceState, CliFailure> {
    if state.eq_ignore_ascii_case("loading") {
        Ok(SourceState::Loading)
    } else if state.eq_ignore_ascii_case("ready") {
        Ok(SourceState::Ready)
    } else if state.eq_ignore_ascii_case("failed") {
        Ok(SourceState::Failed(message.unwrap_or_default()))
    } else {
        Err(CliFailure::new(
            "invalid_state",
            format!("unsupported source state `{state}`"),
        ))
    }
}

fn replace_mode_name(mode: ReplaceMode) -> &'static str {
    match mode {
        ReplaceMode::Live => "live",
        ReplaceMode::Atomic => "atomic",
    }
}

fn store_ack_details(ack: ApplyAck) -> Value {
    json!({"store": ack.store_revision.get()})
}

fn merge_details(left: Value, right: Value) -> Value {
    let mut output = match left {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    if let Value::Object(right) = right {
        output.extend(right);
    }
    Value::Object(output)
}

fn ack_response(request_id: Option<Value>, operation: &str, details: Value) -> Value {
    let mut response = Map::new();
    response.insert("version".to_owned(), json!(PROTOCOL_VERSION));
    response.insert("type".to_owned(), json!("ack"));
    response.insert("request_id".to_owned(), request_id.unwrap_or(Value::Null));
    response.insert("operation".to_owned(), json!(operation));
    if let Value::Object(details) = details {
        response.extend(details);
    }
    Value::Object(response)
}

fn error_response(request_id: Option<Value>, code: &str, message: impl Into<String>) -> Value {
    json!({
        "version": PROTOCOL_VERSION,
        "type": "error",
        "request_id": request_id.unwrap_or(Value::Null),
        "error": {"code": code, "message": message.into()},
    })
}

fn error_response_from_failure(request_id: Option<Value>, failure: CliFailure) -> Value {
    error_response(request_id, &failure.code, failure.message)
}

#[derive(Debug, Serialize)]
struct OutputField<'a> {
    id: &'a str,
    values: OutputFieldValues<'a>,
}

#[derive(Debug)]
struct OutputFieldValues<'a> {
    result: &'a SearchResult,
    field_id: &'a str,
}

impl Serialize for OutputFieldValues<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(
            (0..self.result.field_value_count(self.field_id))
                .filter_map(|index| self.result.field_value(self.field_id, index)),
        )
    }
}

#[derive(Debug)]
struct OutputFields<'a>(&'a SearchResult);

impl Serialize for OutputFields<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.field_ids().map(|field_id| {
            let id = field_id.as_str();
            OutputField {
                id,
                values: OutputFieldValues {
                    result: self.0,
                    field_id: id,
                },
            }
        }))
    }
}

#[derive(Debug, Serialize)]
struct OutputHighlight<'a> {
    field_id: &'a str,
    value_index: usize,
    start_byte: usize,
    end_byte: usize,
}

#[derive(Debug)]
struct OutputHighlights<'a>(&'a SearchResult);

impl Serialize for OutputHighlights<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.highlights().iter().map(|highlight| OutputHighlight {
            field_id: highlight.field_id().as_str(),
            value_index: highlight.value_index(),
            start_byte: highlight.byte_range().start,
            end_byte: highlight.byte_range().end,
        }))
    }
}

#[derive(Debug, Serialize)]
struct OutputResult<'a> {
    source: &'a str,
    key: &'a str,
    revision: u64,
    score: u32,
    fields: OutputFields<'a>,
    highlights: OutputHighlights<'a>,
}

#[derive(Debug)]
struct OutputResults<'a>(&'a Snapshot);

impl Serialize for OutputResults<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.results().iter().map(|result| OutputResult {
            source: result.item_id().source().as_str(),
            key: result.item_id().key(),
            revision: result.item_revision().get(),
            score: result.score().cost(),
            fields: OutputFields(result),
            highlights: OutputHighlights(result),
        }))
    }
}

#[derive(Debug, Serialize)]
struct OutputSourceState<'a> {
    source: &'a str,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

#[derive(Debug)]
struct OutputSourceStates<'a>(&'a Snapshot);

impl Serialize for OutputSourceStates<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(
            self.0
                .source_states()
                .iter()
                .map(|(source, state)| match state {
                    SourceState::Loading => OutputSourceState {
                        source: source.as_str(),
                        state: "loading",
                        message: None,
                    },
                    SourceState::Ready => OutputSourceState {
                        source: source.as_str(),
                        state: "ready",
                        message: None,
                    },
                    SourceState::Failed(message) => OutputSourceState {
                        source: source.as_str(),
                        state: "failed",
                        message: Some(message),
                    },
                }),
        )
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OutputLimitation<'a> {
    ExpansionTruncated { term: &'a str, omitted: usize },
    ResourceLimit { detail: &'a str },
}

#[derive(Debug)]
struct OutputLimitations<'a>(&'a Snapshot);

impl Serialize for OutputLimitations<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(
            self.0
                .limitations()
                .iter()
                .map(|limitation| match limitation {
                    kasane_engine::Limitation::ExpansionTruncated { term, omitted } => {
                        OutputLimitation::ExpansionTruncated {
                            term,
                            omitted: *omitted,
                        }
                    }
                    kasane_engine::Limitation::ResourceLimit { detail } => {
                        OutputLimitation::ResourceLimit { detail }
                    }
                }),
        )
    }
}

#[derive(Debug, Serialize)]
struct OutputCoverage {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining: Option<usize>,
}

#[derive(Debug, Serialize)]
struct OutputCounts {
    known_items: usize,
    evaluated_items: usize,
    matched_items: usize,
}

#[derive(Debug, Serialize)]
struct OutputSnapshot<'a> {
    version: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: &'a Value,
    session: u64,
    query: u64,
    store: u64,
    sequence: u64,
    counts: OutputCounts,
    coverage: OutputCoverage,
    source_states: OutputSourceStates<'a>,
    results: OutputResults<'a>,
    limitations: OutputLimitations<'a>,
}

fn output_snapshot<'a>(snapshot: &'a Snapshot, request_id: &'a Value) -> OutputSnapshot<'a> {
    let coverage = match snapshot.coverage() {
        Coverage::Complete => OutputCoverage {
            state: "complete",
            remaining: None,
        },
        Coverage::Partial { remaining } => OutputCoverage {
            state: "partial",
            remaining: Some(remaining),
        },
    };
    OutputSnapshot {
        version: PROTOCOL_VERSION,
        kind: "snapshot",
        request_id,
        session: snapshot.session_id().get(),
        query: snapshot.query_revision().get(),
        store: snapshot.store_revision().get(),
        sequence: snapshot.sequence().get(),
        counts: OutputCounts {
            known_items: snapshot.known_items(),
            evaluated_items: snapshot.evaluated_items(),
            matched_items: snapshot.matched_items(),
        },
        coverage,
        source_states: OutputSourceStates(snapshot),
        results: OutputResults(snapshot),
        limitations: OutputLimitations(snapshot),
    }
}

#[cfg(test)]
fn snapshot_response(snapshot: &Snapshot, request_id: Option<Value>) -> Value {
    let null_request_id = Value::Null;
    serde_json::to_value(output_snapshot(
        snapshot,
        request_id.as_ref().unwrap_or(&null_request_id),
    ))
    .expect("snapshot output is always serializable")
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")
}

fn write_snapshot_line<W: Write>(
    writer: &mut W,
    snapshot: &Snapshot,
    request_id: Option<&Value>,
) -> io::Result<()> {
    let null_request_id = Value::Null;
    serde_json::to_writer(
        &mut *writer,
        &output_snapshot(snapshot, request_id.unwrap_or(&null_request_id)),
    )
    .map_err(io::Error::other)?;
    writer.write_all(b"\n")
}

fn write_response_line<W: Write>(writer: &mut W, response: &OutboundResponse) -> io::Result<()> {
    match response {
        OutboundResponse::Json(value) => write_json_line(writer, value),
        OutboundResponse::Snapshot {
            snapshot,
            request_id,
        } => write_snapshot_line(writer, snapshot, request_id.as_ref()),
    }
}

#[derive(Debug)]
enum InputEvent {
    Line(String),
    ReadError(io::Error),
    Eof,
}

#[cfg(test)]
#[derive(Debug)]
struct QueryDispatchProbe {
    started: mpsc::Sender<u64>,
}

#[derive(Debug)]
struct QueryWaiter {
    request_id: Option<Value>,
    reply: EnginePendingQuery,
}

fn query_failure(error: EngineError) -> CliFailure {
    if matches!(error, EngineError::Compile(CompileError::Cancelled)) {
        CliFailure::new("query_superseded", error.to_string())
    } else {
        CliFailure::engine(error)
    }
}

fn spawn_ndjson_reader<R>(reader: R) -> Receiver<InputEvent>
where
    R: BufRead + Send + 'static,
{
    let (sender, receiver) = mpsc::sync_channel(32);
    thread::Builder::new()
        .name("kasane-ndjson-input".to_owned())
        .spawn(move || {
            for line in reader.lines() {
                let event = match line {
                    Ok(line) => InputEvent::Line(line),
                    Err(error) => InputEvent::ReadError(error),
                };
                let should_stop = matches!(&event, InputEvent::ReadError(_));
                if sender.send(event).is_err() || should_stop {
                    return;
                }
            }
            let _ = sender.send(InputEvent::Eof);
        })
        .expect("NDJSON input thread should start");
    receiver
}

fn emit_pending_snapshots<W: Write>(
    app: &App,
    writer: &mut W,
    last_sequence: &mut Option<u64>,
) -> io::Result<()> {
    loop {
        let snapshot = app
            .subscription
            .recv_timeout(Duration::ZERO)
            .map_err(CliFailure::engine)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        emit_snapshot_if_new(writer, last_sequence, &snapshot)?;
    }
}

fn emit_snapshot_if_new<W: Write>(
    writer: &mut W,
    last_sequence: &mut Option<u64>,
    snapshot: &Snapshot,
) -> io::Result<()> {
    let sequence = snapshot.sequence().get();
    if *last_sequence == Some(sequence) {
        return Ok(());
    }
    write_snapshot_line(writer, snapshot, None)?;
    writer.flush()?;
    *last_sequence = Some(sequence);
    Ok(())
}

fn emit_query_completion<W: Write>(
    writer: &mut W,
    pending: &mut BTreeMap<u64, QueryWaiter>,
    app: &App,
    token: u64,
    result: Result<QueryRevision, CliFailure>,
    latest_query_token: Option<u64>,
    last_sequence: &mut Option<u64>,
) -> io::Result<()> {
    let Some(waiter) = pending.remove(&token) else {
        // The request may have been cancelled by shutdown or an EOF timeout.
        // Its response was already emitted in that case.
        return Ok(());
    };
    match result {
        Ok(_revision) if latest_query_token != Some(token) => write_json_line(
            writer,
            &error_response(
                waiter.request_id,
                "query_superseded",
                "query was superseded by a newer query",
            ),
        )?,
        Ok(revision) => match app.latest_snapshot() {
            Ok(snapshot) if snapshot.query_revision() == revision => {
                let sequence = snapshot.sequence().get();
                if last_sequence.is_none_or(|last| sequence > last) {
                    *last_sequence = Some(sequence);
                }
                write_snapshot_line(writer, &snapshot, waiter.request_id.as_ref())?;
            }
            Ok(_snapshot) => write_json_line(
                writer,
                &error_response(
                    waiter.request_id,
                    "query_superseded",
                    "query was superseded before its initial snapshot was observed",
                ),
            )?,
            Err(error) => write_json_line(
                writer,
                &error_response_from_failure(waiter.request_id, error),
            )?,
        },
        Err(error) => write_json_line(
            writer,
            &error_response_from_failure(waiter.request_id, error),
        )?,
    }
    writer.flush()
}

fn emit_query_completions<W: Write>(
    writer: &mut W,
    pending: &mut BTreeMap<u64, QueryWaiter>,
    app: &App,
    latest_query_token: Option<u64>,
    last_sequence: &mut Option<u64>,
) -> io::Result<()> {
    let mut ready = Vec::with_capacity(pending.len());
    for (&token, waiter) in pending.iter() {
        match waiter.reply.try_recv() {
            Ok(Some(revision)) => ready.push((token, Ok(revision))),
            Ok(None) => {}
            Err(error) => ready.push((token, Err(query_failure(error)))),
        }
    }
    for (token, result) in ready {
        emit_query_completion(
            writer,
            pending,
            app,
            token,
            result,
            latest_query_token,
            last_sequence,
        )?;
    }
    Ok(())
}

fn emit_pending_query_errors<W: Write>(
    writer: &mut W,
    pending: &mut BTreeMap<u64, QueryWaiter>,
    code: &str,
    message: &str,
) -> io::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let requests = std::mem::take(pending);
    for (_token, waiter) in requests {
        write_json_line(writer, &error_response(waiter.request_id, code, message))?;
    }
    writer.flush()
}

fn process_ndjson_line(app: &mut App, line: &str) -> Processing {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Processing::response(error_response(
            None,
            "empty_line",
            "NDJSON input lines cannot be empty",
        ));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => app.process_value(value),
        Err(error) => Processing::response(error_response(None, "invalid_json", error.to_string())),
    }
}

fn process_ndjson<R, W>(reader: R, writer: &mut W, app: &mut App) -> io::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write,
{
    let input = spawn_ndjson_reader(reader);
    let mut pending_input = None;
    let mut pending_queries = BTreeMap::new();
    let mut latest_query_token = None;
    let mut next_query_token = 1u64;
    let mut input_closed = false;
    let mut watch_snapshots = false;
    let mut last_sequence = Some(
        app.latest_snapshot()
            .map_err(|error| io::Error::other(error.to_string()))?
            .sequence()
            .get(),
    );
    let mut eof_deadline = None;

    loop {
        // Give completed queries a chance to publish before accepting the next
        // request. This preserves a finished response when shutdown follows
        // immediately in the input stream.
        emit_query_completions(
            writer,
            &mut pending_queries,
            app,
            latest_query_token,
            &mut last_sequence,
        )?;
        let event = if input_closed {
            None
        } else if let Some(event) = pending_input.take() {
            Some(event)
        } else {
            match input.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    input_closed = true;
                    eof_deadline.get_or_insert(Instant::now() + SEARCH_TIMEOUT);
                    None
                }
            }
        };
        let processed_input = event.is_some();
        if let Some(event) = event {
            match event {
                InputEvent::Line(line) => {
                    let mut processing = process_ndjson_line(app, &line);
                    watch_snapshots |= processing.watch_snapshots;
                    if let Some(query) = processing.query.take() {
                        emit_pending_query_errors(
                            writer,
                            &mut pending_queries,
                            "query_superseded",
                            "query was superseded by a newer query",
                        )?;
                        let token = next_query_token;
                        next_query_token = next_query_token.wrapping_add(1);
                        if next_query_token == 0 {
                            next_query_token = 1;
                        }
                        let request_id = query.request_id;
                        let pending = if query.single_term {
                            app.engine.submit_single_term(query.query)
                        } else {
                            app.engine.submit_query(query.query)
                        };
                        match pending {
                            Ok(reply) => {
                                pending_queries.insert(token, QueryWaiter { request_id, reply });
                                latest_query_token = Some(token);
                                #[cfg(test)]
                                if let Some(probe) = &app.query_dispatch_probe {
                                    let _ = probe.started.send(token);
                                }
                            }
                            Err(error) => {
                                write_json_line(
                                    writer,
                                    &error_response_from_failure(request_id, query_failure(error)),
                                )?;
                                writer.flush()?;
                            }
                        }
                    }
                    if let Some(response) = processing.response.take() {
                        if watch_snapshots {
                            if let OutboundResponse::Snapshot { snapshot, .. } = &response {
                                last_sequence = Some(snapshot.sequence().get());
                            }
                        }
                        write_response_line(writer, &response)?;
                        writer.flush()?;
                    }
                    if processing.stop {
                        emit_pending_query_errors(
                            writer,
                            &mut pending_queries,
                            "query_cancelled",
                            "query cancelled by shutdown",
                        )?;
                        return Ok(());
                    }
                }
                InputEvent::ReadError(error) => {
                    emit_pending_query_errors(
                        writer,
                        &mut pending_queries,
                        "query_cancelled",
                        "query cancelled by input error",
                    )?;
                    write_json_line(
                        writer,
                        &error_response(None, "input_error", error.to_string()),
                    )?;
                    writer.flush()?;
                    return Ok(());
                }
                InputEvent::Eof => {
                    input_closed = true;
                    eof_deadline = Some(Instant::now() + SEARCH_TIMEOUT);
                }
            }
        }

        emit_query_completions(
            writer,
            &mut pending_queries,
            app,
            latest_query_token,
            &mut last_sequence,
        )?;
        if watch_snapshots {
            emit_pending_snapshots(app, writer, &mut last_sequence)?;
        }

        if input_closed {
            let snapshot = app
                .latest_snapshot()
                .map_err(|error| io::Error::other(error.to_string()))?;
            if pending_queries.is_empty()
                && (!watch_snapshots || snapshot.coverage() == Coverage::Complete)
            {
                return Ok(());
            }
            if eof_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                emit_pending_query_errors(
                    writer,
                    &mut pending_queries,
                    "query_timeout",
                    "query did not complete before the end-of-input timeout",
                )?;
                let snapshot = app
                    .latest_snapshot()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                if !watch_snapshots || snapshot.coverage() == Coverage::Complete {
                    return Ok(());
                }
                write_json_line(
                    writer,
                    &error_response(
                        None,
                        "search_timeout",
                        "search did not reach complete coverage before the timeout",
                    ),
                )?;
                writer.flush()?;
                return Ok(());
            }
        }

        if processed_input {
            continue;
        }

        if input_closed {
            let snapshot = app
                .subscription
                .recv_timeout(POLL_INTERVAL)
                .map_err(CliFailure::engine)
                .map_err(|error| io::Error::other(error.to_string()))?;
            if let Some(snapshot) = snapshot {
                emit_snapshot_if_new(writer, &mut last_sequence, &snapshot)?;
            }
        } else {
            match input.recv_timeout(POLL_INTERVAL) {
                Ok(event) => pending_input = Some(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    input_closed = true;
                    eof_deadline.get_or_insert(Instant::now() + SEARCH_TIMEOUT);
                }
            }
        }
    }
}

fn register_line(source: &Source, sequence: usize, line: String) -> Result<(), String> {
    let key = sequence.to_string();
    let spec = ItemSpec {
        key,
        fields: vec![FieldSpec {
            id: "title".to_owned(),
            values: vec![line],
        }],
        rank_hint: 0,
    };
    source
        .upsert(spec.into_item())
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn finish_normal_source(source: &Source) -> Result<(), String> {
    source
        .set_state(SourceState::Ready)
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn print_line_results<W: Write>(writer: &mut W, snapshot: &Snapshot) -> io::Result<()> {
    for result in snapshot.results() {
        if let Some(title) = result.field_value("title", 0) {
            writeln!(writer, "{title}")?;
        } else {
            writeln!(writer, "{}", result.item_id().key())?;
        }
    }
    Ok(())
}

fn run_line_mode<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    options: CliOptions,
    expander: CliExpander,
) -> Result<(), String> {
    let mut app = App::new(expander).map_err(|error| error.to_string())?;
    let source = app
        .ensure_source(DEFAULT_SOURCE)
        .map_err(|error| error.to_string())?
        .to_owned();
    let mut sequence = 0usize;
    let query = if let Some(query) = options.query {
        for line in reader.lines() {
            let line = line.map_err(|error| error.to_string())?;
            if let Err(error) = register_line(&source, sequence, line) {
                writeln!(io::stderr(), "line {sequence}: {error}")
                    .map_err(|error| error.to_string())?;
            }
            sequence = sequence.saturating_add(1);
        }
        query
    } else {
        let mut pending = None;
        for line in reader.lines() {
            let line = line.map_err(|error| error.to_string())?;
            if let Some(previous) = pending.replace(line) {
                if let Err(error) = register_line(&source, sequence, previous) {
                    writeln!(io::stderr(), "line {sequence}: {error}")
                        .map_err(|error| error.to_string())?;
                }
                sequence = sequence.saturating_add(1);
            }
        }
        pending.ok_or_else(|| "line mode without --query requires a final query line".to_owned())?
    };
    finish_normal_source(&source)?;
    let snapshot = app
        .set_query(query, false)
        .map_err(|error| error.to_string())?;
    print_line_results(writer, &snapshot).map_err(|error| error.to_string())?;
    writer.flush().map_err(|error| error.to_string())?;
    app.shutdown().map_err(|error| error.to_string())
}

fn run(options: CliOptions) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    let expander = load_expander(&options)?;
    if options.ndjson {
        let mut app = App::new(expander).map_err(|error| error.to_string())?;
        process_ndjson(BufReader::new(stdin), &mut writer, &mut app)
            .map_err(|error| error.to_string())?;
        writer.flush().map_err(|error| error.to_string())?;
        Ok(())
    } else {
        let mut reader = BufReader::new(stdin.lock());
        run_line_mode(&mut reader, &mut writer, options, expander)
    }
}

fn main() {
    let result = match parse_args(std::env::args().skip(1)) {
        Ok(ArgParse::Help) => {
            print!("{HELP}");
            Ok(())
        }
        Ok(ArgParse::Run(options)) => run(options),
        Err(error) => Err(format!("{error}\n\nRun `kasane --help` for usage.")),
    };
    if let Err(error) = result {
        let _ = writeln!(io::stderr(), "kasane: {error}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kasane_engine::{InterpretationKind, StaticExpander};
    use std::io::Cursor;
    use std::num::NonZeroUsize;

    fn request(value: &str) -> Value {
        serde_json::from_str(value).expect("valid JSON fixture")
    }

    #[test]
    fn arguments_explain_query_input_modes() {
        assert_eq!(
            parse_args(vec![
                "--literal-only".to_owned(),
                "--query".to_owned(),
                "abc".to_owned()
            ]),
            Ok(ArgParse::Run(CliOptions {
                literal_only: true,
                query: Some("abc".to_owned()),
                ndjson: false,
                dictionary: None,
            }))
        );
        assert!(
            parse_args(vec![
                "--ndjson".to_owned(),
                "--query".to_owned(),
                "abc".to_owned()
            ])
            .is_err()
        );
    }

    #[test]
    fn malformed_ndjson_is_structured_and_does_not_stop_processing() {
        let mut app = App::new(CliExpander::Literal(LiteralOnly)).expect("engine");
        let input = concat!(
            "{\"version\":1,\"type\":\"create_source\",\"request_id\":\"s\",\"source\":\"test\"}\n",
            "not-json\n",
            "{\"version\":1,\"type\":\"upsert\",\"request_id\":\"u\",\"source\":\"test\",\"key\":\"one\",\"title\":\"alpha\"}\n",
            "{\"version\":1,\"type\":\"query\",\"request_id\":\"q\",\"query\":\"alp\"}\n",
            "{\"version\":1,\"type\":\"shutdown\",\"request_id\":\"x\"}\n",
        );
        let reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        process_ndjson(reader, &mut output, &mut app).expect("process NDJSON");
        let lines = String::from_utf8(output)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("response JSON"))
            .collect::<Vec<_>>();
        let invalid = lines
            .iter()
            .find(|line| line["error"]["code"] == "invalid_json")
            .expect("invalid JSON response");
        assert_eq!(invalid["type"], "error");
        let upsert = lines
            .iter()
            .find(|line| line["request_id"] == "u")
            .expect("upsert response");
        assert_eq!(upsert["type"], "ack");
        let query = lines
            .iter()
            .find(|line| line["request_id"] == "q")
            .expect("query response");
        match query["type"].as_str() {
            Some("snapshot") => assert_eq!(query["query"], 1),
            Some("error") => assert!(matches!(
                query["error"]["code"].as_str(),
                Some("query_cancelled" | "query_superseded" | "engine_error")
            )),
            other => panic!("unexpected query response type: {other:?}"),
        }
        let shutdown = lines
            .iter()
            .find(|line| line["request_id"] == "x")
            .expect("shutdown response");
        assert_eq!(shutdown["type"], "ack");
    }

    #[test]
    fn batch_and_atomic_replace_keep_snapshot_fields_deterministic() {
        let mut app = App::new(CliExpander::Literal(LiteralOnly)).expect("engine");
        let requests = [
            request(r#"{"version":1,"type":"create_source","request_id":1,"source":"test"}"#),
            request(
                r#"{"version":1,"type":"batch","request_id":2,"source":"test","items":[{"key":"b","fields":{"title":"beta","tags":["b","two"]}},{"key":"a","fields":{"title":"alpha"}}]}"#,
            ),
            request(r#"{"version":1,"type":"query","request_id":3,"query":"a"}"#),
            request(
                r#"{"version":1,"type":"begin_replace","request_id":4,"source":"test","mode":"atomic","session":"r"}"#,
            ),
            request(
                r#"{"version":1,"type":"replace_upsert","request_id":5,"session":"r","item":{"key":"c","fields":{"title":"gamma"}}}"#,
            ),
            request(r#"{"version":1,"type":"commit_replace","request_id":6,"session":"r"}"#),
            request(r#"{"version":1,"type":"query","request_id":7,"query":"a"}"#),
            request(r#"{"version":1,"type":"shutdown","request_id":8}"#),
        ];
        let mut snapshots = Vec::new();
        for request in requests {
            let mut processing = app.process_value(request);
            if let Some(query) = processing.query.take() {
                let request_id = query.request_id;
                let revision = app
                    .start_query(query.query, query.single_term)
                    .expect("query");
                let complete = app.wait_for_complete(revision).expect("complete snapshot");
                snapshots.push(snapshot_response(&complete, request_id));
            }
            if processing.stop {
                break;
            }
        }
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0]["results"][0]["fields"][0]["id"], "title");
        let beta = snapshots[0]["results"]
            .as_array()
            .expect("results")
            .iter()
            .find(|result| result["key"] == "b")
            .expect("beta result");
        assert!(
            beta["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .any(|field| field["id"] == "tags")
        );
        assert_eq!(
            snapshots[1]["results"].as_array().expect("results").len(),
            1
        );
        assert_eq!(snapshots[1]["results"][0]["key"], "c");
    }

    #[test]
    fn ndjson_dispatches_next_query_while_first_compile_is_blocked() {
        let config = EngineConfig {
            worker_count: NonZeroUsize::MIN,
            snapshot_batch: NonZeroUsize::MIN,
            ..EngineConfig::default()
        };
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (started, started_rx) = mpsc::channel();
        let expander = CliExpander::Blocking(BlockingExpander {
            entered: std::sync::Arc::clone(&entered),
            release: std::sync::Arc::clone(&release),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut app = App::with_config(config, expander).expect("engine");
        app.query_dispatch_probe = Some(std::sync::Arc::new(QueryDispatchProbe { started }));
        let input = concat!(
            r#"{"version":1,"type":"query","request_id":"first","query":"first"}"#,
            "\n",
            r#"{"version":1,"type":"query","request_id":"second","query":"second"}"#,
            "\n",
        )
        .to_owned();
        let process = thread::spawn(move || {
            let mut output = Vec::new();
            process_ndjson(Cursor::new(input.into_bytes()), &mut output, &mut app)
                .expect("process NDJSON");
            output
        });

        entered.wait();
        assert_eq!(
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("first query submission"),
            1
        );
        assert_eq!(
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("second query submission"),
            2
        );
        release.wait();

        let output = process.join().expect("process thread");
        let lines = String::from_utf8(output)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("response JSON"))
            .collect::<Vec<_>>();
        for request_id in ["first", "second"] {
            assert!(
                lines.iter().any(|line| line["request_id"] == request_id),
                "missing response for {request_id}: {lines:?}"
            );
        }
        let first = lines
            .iter()
            .find(|line| line["request_id"] == "first")
            .expect("first query response");
        assert_eq!(first["type"], "error");
        assert_eq!(first["error"]["code"], "query_superseded");
    }

    #[test]
    fn ndjson_query_keeps_latest_snapshot_events_available() {
        let mut app = App::new(CliExpander::Literal(LiteralOnly)).expect("engine");
        let input = concat!(
            r#"{"version":1,"type":"create_source","source":"test"}"#,
            "\n",
            r#"{"version":1,"type":"upsert","source":"test","key":"one","title":"alpha"}"#,
            "\n",
            r#"{"version":1,"type":"query","request_id":"q","query":"alp"}"#,
            "\n",
            r#"{"version":1,"type":"upsert","source":"test","key":"two","title":"alphabet"}"#,
            "\n",
        );
        let mut output = Vec::new();
        process_ndjson(Cursor::new(input.as_bytes()), &mut output, &mut app)
            .expect("process NDJSON");
        let lines = String::from_utf8(output)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("response JSON"))
            .collect::<Vec<_>>();
        let _query = lines
            .iter()
            .find(|line| line["request_id"] == "q")
            .expect("query response");
        let event = lines
            .iter()
            .find(|line| line["type"] == "snapshot" && line["request_id"].is_null())
            .expect("snapshot event");
        assert!(event["sequence"].as_u64().expect("event sequence") > 0);
        assert_eq!(event["type"], "snapshot");
        app.shutdown().expect("shutdown");
    }

    #[test]
    fn atomic_replace_fixture_runs_through_the_ndjson_frontend() {
        let mut app = App::new(CliExpander::Literal(LiteralOnly)).expect("engine");
        let input = include_str!("../../../fixtures/updates/atomic-replace.ndjson");
        let mut output = Vec::new();
        process_ndjson(Cursor::new(input.as_bytes()), &mut output, &mut app)
            .expect("process fixture");
        let lines = String::from_utf8(output)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("response JSON"))
            .collect::<Vec<_>>();

        assert!(!lines.iter().any(|line| line["type"] == "error"));
        for request_id in [
            "source", "old", "before", "begin", "new", "commit", "after", "ready", "done",
        ] {
            assert!(
                lines.iter().any(|line| line["request_id"] == request_id),
                "missing response for {request_id}: {lines:?}"
            );
        }
        assert_eq!(
            lines
                .iter()
                .find(|line| line["request_id"] == "commit")
                .expect("commit response")["type"],
            "ack"
        );
        assert_eq!(
            lines
                .iter()
                .find(|line| line["request_id"] == "after")
                .expect("post-replace query response")["type"],
            "snapshot"
        );
    }

    #[test]
    fn atomic_replace_failure_fixture_preserves_old_items_and_reports_failed_state() {
        let mut app = App::new(CliExpander::Literal(LiteralOnly)).expect("engine");
        let input = include_str!("../../../fixtures/updates/atomic-replace-failure.ndjson");
        let mut output = Vec::new();
        process_ndjson(Cursor::new(input.as_bytes()), &mut output, &mut app)
            .expect("process failure fixture");
        let lines = String::from_utf8(output)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("response JSON"))
            .collect::<Vec<_>>();

        assert!(!lines.iter().any(|line| line["type"] == "error"));
        let failed = lines
            .iter()
            .find(|line| line["request_id"] == "failed")
            .expect("failed state response");
        assert_eq!(failed["type"], "ack");
        assert_eq!(failed["operation"], "source_state");

        let verify = lines
            .iter()
            .find(|line| line["request_id"] == "verify")
            .expect("verification snapshot");
        assert_eq!(verify["type"], "snapshot");
        let complete = lines
            .iter()
            .rev()
            .find(|line| {
                line["type"] == "snapshot"
                    && line["query"] == verify["query"]
                    && line["coverage"]["state"] == "complete"
            })
            .expect("complete verification snapshot");
        let results = complete["results"].as_array().expect("snapshot results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["key"], "old");

        let source_state = complete["source_states"]
            .as_array()
            .expect("snapshot source states")
            .iter()
            .find(|state| state["source"] == "files")
            .expect("files source state");
        assert_eq!(source_state["state"], "failed");
        assert_eq!(source_state["message"], "refresh failed");
    }

    #[test]
    fn ranking_fixture_is_executable_acceptance_data() {
        let fixture =
            serde_json::from_str::<Value>(include_str!("../../../fixtures/ranking/basic.json"))
                .expect("ranking fixture JSON");
        let cases = fixture["cases"].as_array().expect("fixture cases");

        for case in cases {
            let query = case["query"].as_str().expect("fixture query");
            let expected = case
                .get("expect_equal")
                .or_else(|| case.get("expect_before"))
                .and_then(Value::as_array)
                .expect("fixture expectation");
            let expected = expected
                .iter()
                .map(|value| value.as_str().expect("fixture candidate"))
                .collect::<Vec<_>>();
            let expander = StaticExpander::new()
                .with("kensaku", "けんさく", InterpretationKind::Kana)
                .with("kensaku", "検索", InterpretationKind::DictionaryExact)
                .with("kensak", "検索", InterpretationKind::DictionaryPrefix);
            let engine = Engine::new(EngineConfig::default(), expander).expect("engine");
            let source = engine.create_source("fixture").expect("source");
            let batch =
                expected
                    .iter()
                    .enumerate()
                    .fold(Batch::new(), |batch, (index, candidate)| {
                        batch.upsert(Item::new(index.to_string()).field("title", *candidate))
                    });
            source.apply_batch(batch).expect("fixture items");
            let revision = engine.set_query(query).expect("fixture query");
            let deadline = Instant::now() + SEARCH_TIMEOUT;
            let snapshot = loop {
                let snapshot = engine.latest_snapshot().expect("snapshot");
                if snapshot.query_revision() == revision
                    && snapshot.coverage() == Coverage::Complete
                {
                    break snapshot;
                }
                assert!(Instant::now() < deadline, "fixture search timed out");
                thread::yield_now();
            };

            let actual = snapshot
                .results()
                .iter()
                .map(|result| result.field_value("title", 0).expect("title"))
                .collect::<Vec<_>>();
            if case.get("expect_equal").is_some() {
                assert_eq!(actual.len(), expected.len(), "query {query}");
                let first = snapshot.results()[0].score();
                assert!(
                    snapshot
                        .results()
                        .iter()
                        .all(|result| result.score() == first),
                    "query {query}: {:?}",
                    snapshot.results()
                );
            } else {
                assert_eq!(actual, expected, "query {query}");
            }
            engine.shutdown().expect("shutdown");
        }
    }
}
