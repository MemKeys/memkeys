//! The MemKeys service: orchestrates pipeline stages 1-4 with OTel
//! instrumentation, serves op 1 (fetch-by-keys, §7.2), and fronts the M2
//! graph projection (stage-5a worker dispatch + the bounded graph reads
//! behind `GraphView`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::envelope::Envelope;
use crate::error::{IngestError, QueryError};
use crate::graph::{
    GraphError, GraphView, LinksReq, LinksResult, SupersedesReq, SupersedesResult, TraverseReq,
    TraverseResult,
};
use crate::llm_worker::{CategorizeWorker, DigestWorker, ExtractWorker};
use crate::model::{EntityKey, FactRecord, FactType, KeyedQuery, ProcessedFact, Validity};
use crate::pg_graph::PgGraph;
use crate::pipeline::{
    key_stage, normalize, temporalize, CallerContext, EntityResolver, NoopResolver,
};
use crate::semantic::{
    hybrid_rerank, rrf_fuse, CandidateSet, Embedder, FusedHit, FusionSource, RankedList,
    RecencyConfig, VectorIndex,
};
use crate::store::{CommitOutcome, FactStore};
use crate::telemetry::{self, Instruments};
use crate::worker::{GraphProjectionWorker, VectorProjectionWorker};
use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt};

/// Response of `POST /memory/facts` (§7.1 write-with-keys): the fact id, the
/// keyed flag, and the server-resolved entity keys so the caller can cache
/// them for subsequent keyed reads.
#[derive(Debug, Clone)]
pub struct IngestReceipt {
    pub fact_id: uuid::Uuid,
    pub keyed: bool,
    /// `(entity.* wire name, resolved value)` pairs (§7.1), including generic
    /// labels flattened as `labels.<k>` (c2).
    pub entity_keys_resolved: Vec<(String, String)>,
    /// True when this ingest was a retried flush that resolved to an existing
    /// row (no duplicate stored).
    pub duplicate: bool,
}

/// Default TTL for the resolved-linter cache (ISI-7814, Golden Path C).
/// Linters change rarely relative to the read rate, so a few-second window
/// collapses the per-read `list_linters` round-trip into an in-memory lookup
/// while bounding staleness to the TTL.
pub const DEFAULT_LINTER_CACHE_TTL: Duration = Duration::from_secs(5);

/// Soft ceiling on distinct resolved-linter cache entries. When reached, an
/// insert first sweeps expired entries — a safety valve against unbounded
/// growth under high project-set cardinality, without a background reaper.
const LINTER_CACHE_MAX_ENTRIES: usize = 4096;

/// Cache key: the verified tenant floor plus the distinct, sorted in-scope
/// project set (as produced by [`distinct_projects`]). The tenant floor is part
/// of the key so one tenant can never read another's resolved linters from the
/// cache (WS-4 Invariant T).
#[derive(Clone, PartialEq, Eq, Hash)]
struct LinterCacheKey {
    tenant: String,
    projects: Vec<String>,
}

struct LinterCacheEntry {
    linters: Arc<Vec<ResolvedLinter>>,
    expires_at: Instant,
}

/// Short-TTL cache of resolved `applicable_linters` sets (ISI-7814, Golden
/// Path C). Live-head only: a read with an explicit `as_of` is a historical
/// query and bypasses the cache entirely. Advisory-only v1 (ADR-0004) makes a
/// block stale by at most the TTL acceptable — nothing blocks on it, so there
/// is no explicit invalidation on linter writes; the TTL bounds staleness.
/// `ttl == Duration::ZERO` disables caching (every read resolves fresh).
struct LinterCache {
    ttl: Duration,
    entries: Mutex<HashMap<LinterCacheKey, LinterCacheEntry>>,
}

impl LinterCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        self.ttl > Duration::ZERO
    }

    /// A live, unexpired entry for `(tenant, projects)`, cloning out the shared
    /// `Arc`. An expired entry is evicted on access so a cold key never lingers.
    fn get(
        &self,
        tenant: &str,
        projects: &[String],
        now: Instant,
    ) -> Option<Arc<Vec<ResolvedLinter>>> {
        let key = LinterCacheKey {
            tenant: tenant.to_string(),
            projects: projects.to_vec(),
        };
        let mut map = self.entries.lock().expect("linter cache lock");
        match map.get(&key) {
            Some(e) if e.expires_at > now => Some(e.linters.clone()),
            Some(_) => {
                map.remove(&key);
                None
            }
            None => None,
        }
    }

    fn put(
        &self,
        tenant: &str,
        projects: &[String],
        linters: Arc<Vec<ResolvedLinter>>,
        now: Instant,
    ) {
        let mut map = self.entries.lock().expect("linter cache lock");
        // When large, sweep expired entries before inserting so a churn of
        // distinct project sets cannot grow the map without bound.
        if map.len() >= LINTER_CACHE_MAX_ENTRIES {
            map.retain(|_, e| e.expires_at > now);
        }
        map.insert(
            LinterCacheKey {
                tenant: tenant.to_string(),
                projects: projects.to_vec(),
            },
            LinterCacheEntry {
                linters,
                expires_at: now + self.ttl,
            },
        );
    }
}

/// The M1 service. One instance serves many tenants — the tenant is a per-call
/// attribute (WS-4 Invariant T), never process state.
pub struct MemKeysService {
    store: Arc<dyn FactStore>,
    resolver: Arc<dyn EntityResolver>,
    instruments: Instruments,
    /// The M2 graph projection (None = the minimal keyed-only deployment —
    /// the graph is always-on per §5.4.1, but the SERVICE degrades cleanly
    /// when no projection is wired in unit contexts).
    graph: Option<Arc<dyn GraphView>>,
    worker: Option<Arc<GraphProjectionWorker>>,
    /// M5 semantic module (§5.4.2/§7.4). `None` = `memory.semantic` off → the
    /// minimal keyed+graph deployment; op-4 then returns `feature_disabled`
    /// (§7.4) rather than a silent empty result. Both are present together:
    /// the embedder produces query/fact vectors, the index stores+ranks them.
    embedder: Option<Arc<dyn Embedder>>,
    vector: Option<Arc<dyn VectorIndex>>,
    /// Hybrid recency+semantic re-rank knobs (ADR-0002). Read from env in
    /// `main.rs` and threaded into `semantic_search_inner`. Defaults
    /// (α=0.6, λ=1e-6, N=200) make the fact tier recency-aware out of the box;
    /// α=1.0 is the pure-cosine kill-switch.
    recency: RecencyConfig,
    /// M5 stage-5b vector-projection worker (write path). `None` in unit
    /// contexts (no pg pool) — tests seed the index directly. Enqueued OFF the
    /// stage-4 ack path, alongside the stage-5a graph worker (§6/R2).
    vector_worker: Option<Arc<VectorProjectionWorker>>,
    /// M6 LLM pipeline workers (ADR-llm-pipeline Decision 2): W-extract (5e,
    /// always-on key enrichment), W-digest (5c, gated `memory.semantic.digest`),
    /// W-categorize (5d, gated `memory.semantic`). All enqueued OFF the
    /// stage-4 ack path (§6/R2 — a projection failure never blocks stages 1-4).
    extract_worker: Option<Arc<ExtractWorker>>,
    digest_worker: Option<Arc<DigestWorker>>,
    categorize_worker: Option<Arc<CategorizeWorker>>,
    /// ISI-7814 (Golden Path C): short-TTL cache of resolved `applicable_linters`
    /// sets so the augmented read adds in-memory lookup time, not a store
    /// round-trip, to the common live-head fetch/search. See [`LinterCache`].
    linter_cache: LinterCache,
}

impl MemKeysService {
    pub fn new(store: Arc<dyn FactStore>) -> Self {
        Self::with_resolver(store, Arc::new(NoopResolver))
    }

    pub fn with_resolver(store: Arc<dyn FactStore>, resolver: Arc<dyn EntityResolver>) -> Self {
        Self {
            store,
            resolver,
            instruments: Instruments::new(),
            graph: None,
            worker: None,
            embedder: None,
            vector: None,
            recency: RecencyConfig::default(),
            vector_worker: None,
            extract_worker: None,
            digest_worker: None,
            categorize_worker: None,
            linter_cache: LinterCache::new(DEFAULT_LINTER_CACHE_TTL),
        }
    }

    /// M2: wire the graph projection. The stage-5a worker is created against
    /// the same Postgres pool; every successful stage-4 commit is enqueued to
    /// it OFF the ack path (§6: the receipt is gated on stage 4 only).
    pub fn with_graph_projection(
        store: Arc<dyn FactStore>,
        resolver: Arc<dyn EntityResolver>,
        graph: Arc<PgGraph>,
    ) -> Self {
        let worker = Arc::new(GraphProjectionWorker::new(graph.clone()));
        Self {
            store,
            resolver,
            instruments: Instruments::new(),
            graph: Some(graph),
            worker: Some(worker),
            embedder: None,
            vector: None,
            recency: RecencyConfig::default(),
            vector_worker: None,
            extract_worker: None,
            digest_worker: None,
            categorize_worker: None,
            linter_cache: LinterCache::new(DEFAULT_LINTER_CACHE_TTL),
        }
    }

    /// M5: enable the semantic module (`memory.semantic` on). Fluent: wire the
    /// embedder + vector index onto an existing service. The fact tier is
    /// always present when the module is on (§5.4.2 R1); the digest sub-flag is
    /// a follow-up. The stage-5b vector-projection worker is wired separately
    /// against the same index.
    pub fn with_semantic(
        mut self,
        embedder: Arc<dyn Embedder>,
        vector: Arc<dyn VectorIndex>,
    ) -> Self {
        self.embedder = Some(embedder);
        self.vector = Some(vector);
        self
    }

    /// ADR-0002: set the hybrid recency+semantic re-rank knobs (α, λ, N).
    /// Fluent; defaults apply when unset. `main.rs` reads these from
    /// `MEMKEYS_RECENCY_{ALPHA,LAMBDA,CANDIDATES}`.
    pub fn with_recency(mut self, recency: RecencyConfig) -> Self {
        self.recency = recency;
        self
    }

    /// ISI-7814 (Golden Path C): set the resolved-linter cache TTL. `main.rs`
    /// reads `MEMKEYS_LINTER_CACHE_TTL_MS` (default
    /// [`DEFAULT_LINTER_CACHE_TTL`]); `Duration::ZERO` disables the cache so
    /// every augmented read resolves fresh. Fluent.
    pub fn with_linter_cache_ttl(mut self, ttl: Duration) -> Self {
        self.linter_cache = LinterCache::new(ttl);
        self
    }

    /// M5: wire the stage-5b vector-projection worker (write path). Fluent;
    /// requires [`with_semantic`](Self::with_semantic) to also be set so the
    /// read path is coherent with the index the worker populates. The worker is
    /// enqueued OFF the stage-4 ack path (§6/R2).
    pub fn with_semantic_worker(mut self, worker: Arc<VectorProjectionWorker>) -> Self {
        self.vector_worker = Some(worker);
        self
    }

    /// M6: wire the stage-5e extract worker (LLM-assisted key enrichment,
    /// always-on per ADR Decision 2a — the async enrichment of §4's
    /// synchronous deterministic resolution). Fluent.
    pub fn with_extract_worker(mut self, worker: Arc<ExtractWorker>) -> Self {
        self.extract_worker = Some(worker);
        self
    }

    /// M6: wire the stage-5c digest worker (scope rollups, gated on
    /// `memory.semantic.digest` at the wiring site — the binary only wires it
    /// when the sub-flag is on). Fluent.
    pub fn with_digest_worker(mut self, worker: Arc<DigestWorker>) -> Self {
        self.digest_worker = Some(worker);
        self
    }

    /// M6: wire the stage-5d categorize worker (gated on `memory.semantic` at
    /// the wiring site). Fluent.
    pub fn with_categorize_worker(mut self, worker: Arc<CategorizeWorker>) -> Self {
        self.categorize_worker = Some(worker);
        self
    }

    /// The wired stage-5e extract worker (drain/catch-up control).
    pub fn extract_worker(&self) -> Option<Arc<ExtractWorker>> {
        self.extract_worker.clone()
    }

    /// The wired stage-5c digest worker (drain/catch-up control).
    pub fn digest_worker(&self) -> Option<Arc<DigestWorker>> {
        self.digest_worker.clone()
    }

    /// The wired stage-5d categorize worker (drain/catch-up control).
    pub fn categorize_worker(&self) -> Option<Arc<CategorizeWorker>> {
        self.categorize_worker.clone()
    }

    /// The wired stage-5a worker (drain/catch-up control for the binary and
    /// tests). `None` when no graph projection is configured.
    pub fn projection_worker(&self) -> Option<Arc<GraphProjectionWorker>> {
        self.worker.clone()
    }

    /// The wired stage-5b vector-projection worker (drain/catch-up control).
    /// `None` when the semantic module is off or in a unit context.
    pub fn vector_worker(&self) -> Option<Arc<VectorProjectionWorker>> {
        self.vector_worker.clone()
    }

    /// Readiness / flush for the fact-vector tier (ISI-6677, benchmark
    /// enablement #3). Stage 5b is async OFF the ack path (§6/R2): a
    /// just-stored fact is not immediately searchable, which races a
    /// single-agent harness that writes then queries. This forces the
    /// projection to CONVERGE for the caller's tenant — after it returns,
    /// every committed fact for the tenant has a current-model vector, so the
    /// store→search round-trip is deterministic.
    ///
    /// This is OPT-IN — an explicit call a benchmark/test harness makes, never
    /// on the default commit path (synchronous embedding would couple the hot
    /// write path to the model server, defeating the point of stage 5b). It
    /// runs the SoT convergence scan [`VectorProjectionWorker::catch_up`], so
    /// it closes holes the lost-queue / module-just-enabled / cross-pod cases
    /// leave behind (not merely the local in-process queue), and returns the
    /// number of facts it embedded. [`QueryError::FeatureDisabled`] (→ 501,
    /// same seam as op-4) when the semantic module is off.
    pub async fn flush_semantic(&self, caller_tenant: &str) -> Result<usize, QueryError> {
        let Some(worker) = &self.vector_worker else {
            return Err(QueryError::FeatureDisabled {
                feature: "memory.semantic",
            });
        };
        worker
            .catch_up(caller_tenant)
            .await
            .map_err(|e| QueryError::Semantic(e.to_string()))
    }

    /// Write path (§6): stages 1-4 as one trace, `memkeys.fact.ingest`
    /// (SERVER) → normalize/key/temporalize (INTERNAL) → `memkeys.commit`
    /// (CLIENT, db.*). The receipt — the "ack" — is gated on stage 4 only.
    pub async fn ingest(
        &self,
        envelope: &Envelope,
        caller: &CallerContext,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<IngestReceipt, IngestError> {
        // memory-semconv v0.1.0 (ISI-6216): the shared-contract `memory.add`
        // CLIENT span is the outer span the agent→memkeys call nests beneath
        // (under the shim's own `memory.add` when reached via mcp-memory-server).
        // The native `memkeys.fact.ingest` SERVER span is started as its child.
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_ADD,
            telemetry::MEMORY_STORE_POSTGRES,
            None,
            None,
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let ingest_span = telemetry::start_child_span(
            "memkeys.fact.ingest",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller.tenant_id.clone()),
                telemetry::attr("memkeys.entity.kind", anchor_kind(envelope)),
            ],
            &mem_cx,
        );

        // Explicit parent context (not thread-local attach) so the stage
        // spans parent correctly across `.await` boundaries without making
        // the pipeline future `!Send`.
        let cx = mem_cx.with_span(ingest_span);

        let t0 = Instant::now();
        let outcome = self.run_pipeline(envelope, caller, now, &cx).await;
        let seconds = t0.elapsed().as_secs_f64();
        // Attach the ingest span around the sync outcome handling so the
        // bridge log record auto-carries this trace id (no awaits follow).
        let _active = cx.clone().attach();
        let ingest = cx.span();
        match &outcome {
            Ok(_) => {
                ingest.set_status(Status::Ok);
                self.instruments
                    .write_operation(anchor_kind(envelope), telemetry::OUTCOME_SUCCESS);
            }
            Err(IngestError::Rejected { reason }) => {
                // Signal-catalog key event: templated body only — the free-form
                // reject reason is response data, never a log body (deny-list);
                // the bounded reason CODE is the catalog's "with reason enum".
                tracing::warn!(target: "memkeys", "memkeys.write.rejected reason={}", rejection_code(reason));
                self.instruments
                    .write_operation(anchor_kind(envelope), telemetry::OUTCOME_REJECTED);
            }
            Err(_) => {
                self.instruments
                    .write_operation(anchor_kind(envelope), telemetry::OUTCOME_ERROR);
            }
        }
        // Shared-contract metrics (dual-emit). `status` is the coarse
        // success/error the contract carries; the native per-stage breakdown
        // stays on `memkeys.*`. On a committed write, bump the corpus counters
        // with a byte COUNT of the fact body — a length, never the content.
        let status = if outcome.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_ADD,
            telemetry::MEMORY_STORE_POSTGRES,
            status,
            seconds,
        );
        if outcome.is_ok() {
            let bytes = envelope.fact.body.to_string().len() as u64;
            self.instruments.memory_items_added(
                telemetry::MEMORY_STORE_POSTGRES,
                &telemetry::memory_embedder_model(),
                1,
                bytes,
            );
        }
        ingest.end();
        {
            let mem = mem_cx.span();
            mem.set_status(if outcome.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.add failed".into(),
                }
            });
            mem.end();
        }
        outcome
    }

    async fn run_pipeline(
        &self,
        envelope: &Envelope,
        caller: &CallerContext,
        now: chrono::DateTime<chrono::Utc>,
        parent: &opentelemetry::Context,
    ) -> Result<IngestReceipt, IngestError> {
        // Stage 1 — normalize.
        let t = Instant::now();
        let mut fact = stage_span(telemetry::PIPELINE_STAGE_NORMALIZE, parent, || {
            normalize(envelope, caller, now)
        })?;
        self.instruments.write_stage_duration(
            telemetry::PIPELINE_STAGE_NORMALIZE,
            telemetry::OUTCOME_SUCCESS,
            t.elapsed().as_secs_f64(),
        );

        // Stage 2 — key. The span wraps the async stage body (enrichment
        // pivots are resolver lookups), so its duration is the real stage time.
        let t = Instant::now();
        let key_result = key_stage_span(anchor_kind(envelope), parent, async {
            key_stage(envelope, caller, &mut fact, self.resolver.as_ref()).await
        })
        .await;
        let key_outcome = match &key_result {
            Ok(_) => telemetry::OUTCOME_SUCCESS,
            Err(IngestError::Rejected { .. }) => telemetry::OUTCOME_REJECTED,
            Err(_) => telemetry::OUTCOME_ERROR,
        };
        self.instruments.write_stage_duration(
            telemetry::PIPELINE_STAGE_KEY,
            key_outcome,
            t.elapsed().as_secs_f64(),
        );
        key_result?;

        // Stage 3 — temporalize (+ the supersedes-target store check that
        // validates the target shares (entity, subject, type)).
        let t = Instant::now();
        stage_span(telemetry::PIPELINE_STAGE_TEMPORALIZE, parent, || {
            temporalize(&mut fact)
        })?;
        if let Some(target_id) = fact.supersedes {
            let target = self.store.get_fact(&caller.tenant_id, target_id).await?;
            let target = target.ok_or_else(|| IngestError::Rejected {
                reason: "supersedes target fact not found".into(),
            })?;
            validate_supersedes_target(&fact, &target)?;
        }
        self.instruments.write_stage_duration(
            telemetry::PIPELINE_STAGE_TEMPORALIZE,
            telemetry::OUTCOME_SUCCESS,
            t.elapsed().as_secs_f64(),
        );

        // Stage 4 — commit (the ack point).
        let t = Instant::now();
        let mut commit_span = telemetry::start_child_span(
            "memkeys.commit",
            SpanKind::Client,
            telemetry::db_attrs("insert"),
            parent,
        );
        let commit_result = self.store.commit_fact(&fact).await;
        let commit_outcome = match &commit_result {
            Ok(CommitOutcome::Inserted) => telemetry::OUTCOME_SUCCESS,
            Ok(CommitOutcome::Duplicate) => telemetry::OUTCOME_DUPLICATE,
            Err(IngestError::Rejected { .. }) => telemetry::OUTCOME_REJECTED,
            Err(_) => telemetry::OUTCOME_ERROR,
        };
        if let Err(e) = &commit_result {
            record_error(&mut commit_span, format!("{e}"));
        }
        commit_span.set_status(match &commit_result {
            Ok(_) => Status::Ok,
            Err(_) => Status::Error {
                description: "commit failed".into(),
            },
        });
        commit_span.end();
        self.instruments.write_stage_duration(
            telemetry::PIPELINE_STAGE_COMMIT,
            commit_outcome,
            t.elapsed().as_secs_f64(),
        );
        let commit_result = commit_result.map_err(|e| {
            parent.span().set_status(Status::Error {
                description: format!("{e}").into(),
            });
            e
        })?;

        // Stage 5a dispatch (async, OFF the ack path — §6/R2): the receipt is
        // already decided above; a projection hiccup can never fail the write.
        if commit_result == CommitOutcome::Inserted {
            if let Some(worker) = &self.worker {
                worker.enqueue(
                    &caller.tenant_id,
                    fact.id,
                    Some(commit_span.span_context().clone()),
                );
            }
            // Stage 5b dispatch (async, OFF the ack path — §6/R2): embed the
            // fact body + upsert the vector tier. Gated on `memory.semantic`
            // (the worker is only wired when the module is on).
            if let Some(vworker) = &self.vector_worker {
                vworker.enqueue(
                    &caller.tenant_id,
                    fact.id,
                    Some(commit_span.span_context().clone()),
                );
            }
            // M6 stages 5c-5e dispatch (async, OFF the ack path — §6/R2;
            // ADR-llm-pipeline Decision 2): key enrichment (5e, always-on
            // when wired), digest scope-dirty marking (5c, `…semantic.digest`),
            // categorization (5d, `memory.semantic`). Each worker is only
            // wired when its gate is on, so the dispatch needs no flag check.
            if let Some(eworker) = &self.extract_worker {
                eworker.enqueue(
                    &caller.tenant_id,
                    fact.id,
                    Some(commit_span.span_context().clone()),
                );
            }
            if let Some(dworker) = &self.digest_worker {
                dworker.enqueue(
                    &caller.tenant_id,
                    fact.id,
                    Some(commit_span.span_context().clone()),
                );
            }
            if let Some(cworker) = &self.categorize_worker {
                cworker.enqueue(
                    &caller.tenant_id,
                    fact.id,
                    Some(commit_span.span_context().clone()),
                );
            }
        }

        let keyed = fact.keyed;
        Ok(IngestReceipt {
            fact_id: fact.id,
            keyed,
            entity_keys_resolved: fact.entity.resolved_all(),
            duplicate: commit_result == CommitOutcome::Duplicate,
        })
    }

    /// Operation 1 — fetch-by-keys (§7.2). Requires ≥1 entity key (ANDed);
    /// `valid=current` (default) collapses supersession at read time. One
    /// trace: `memkeys.retrieve` (SERVER) → `memkeys.store.query` (CLIENT).
    pub async fn fetch_by_keys(
        &self,
        caller_tenant: &str,
        query: &KeyedQuery,
    ) -> Result<Vec<crate::model::FactRecord>, QueryError> {
        // At least one key is required (§7.2). A generic label filter (c2)
        // counts toward that minimum, so a label-only fetch is a valid query.
        if query.keys.is_empty() && query.labels.is_empty() {
            return Err(QueryError::Invalid {
                reason: "at least one entity.* key (or entity.labels.<k>) is required".into(),
            });
        }
        if query.limit <= 0 || query.limit > crate::model::KeyedQuery::MAX_LIMIT {
            return Err(QueryError::Invalid {
                reason: format!("limit must be in 1..={}", KeyedQuery::MAX_LIMIT),
            });
        }

        // memory-semconv v0.1.0 (ISI-6216): keyed fetch-by-keys is an exact-key
        // recall → outer `memory.recall` CLIENT span; the native
        // `memkeys.retrieve` SERVER span nests under it.
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_RECALL,
            telemetry::MEMORY_STORE_KEYED,
            None,
            None,
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let retrieve_span = telemetry::start_child_span(
            "memkeys.retrieve",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller_tenant.to_string()),
                telemetry::attr("memkeys.retrieval.op", telemetry::RETRIEVAL_OP_KEYED),
            ],
            &mem_cx,
        );
        let t = Instant::now();
        let cx = mem_cx.with_span(retrieve_span);
        let mut store_span = telemetry::start_child_span(
            "memkeys.store.query",
            SpanKind::Client,
            telemetry::db_attrs("select"),
            &cx,
        );
        let retrieve = cx.span();
        let result = self.store.fetch_by_keys(caller_tenant, query).await;
        let mut result_count: u64 = 0;
        match &result {
            Ok(rows) => {
                result_count = rows.len() as u64;
                store_span.set_status(Status::Ok);
                retrieve.set_status(Status::Ok);
                self.instruments
                    .candidate_set_size(telemetry::RETRIEVAL_OP_KEYED, rows.len() as u64);
                // ISI-6251 rev-2: semconv funnel mirror. Keyed recall is exact
                // (no top-k prune) → candidates == results.
                self.instruments.memory_recall_candidates(
                    telemetry::MEMORY_OP_RECALL,
                    telemetry::MEMORY_STORE_KEYED,
                    rows.len() as u64,
                );
            }
            Err(e) => {
                record_error(&mut store_span, format!("{e}"));
                retrieve.set_status(Status::Error {
                    description: format!("{e}").into(),
                });
                store_span.set_status(Status::Error {
                    description: "query failed".into(),
                });
            }
        }
        store_span.end();
        let secs = t.elapsed().as_secs_f64();
        let outcome = if result.is_ok() {
            telemetry::OUTCOME_SUCCESS
        } else {
            telemetry::OUTCOME_ERROR
        };
        self.instruments
            .retrieve_duration(telemetry::RETRIEVAL_OP_KEYED, outcome, secs);
        // Shared-contract metrics (dual-emit).
        let status = if result.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_RECALL,
            telemetry::MEMORY_STORE_KEYED,
            status,
            secs,
        );
        if result.is_ok() {
            self.instruments.memory_recall_results(
                telemetry::MEMORY_OP_RECALL,
                telemetry::MEMORY_STORE_KEYED,
                result_count,
            );
        }
        retrieve.end();
        {
            let mem = mem_cx.span();
            // ISI-6251 rev-2: per-span recall funnel + search-key structure on
            // the outer `memory.recall` CLIENT span (Tempo visibility). Keyed
            // recall is exact → candidates == results.
            mem.set_attribute(telemetry::attr(
                "memory.recall.candidates_count",
                result_count as i64,
            ));
            mem.set_attribute(telemetry::attr(
                "memory.recall.results_count",
                result_count as i64,
            ));
            // Search-key STRUCTURAL attrs only — entity-key KINDS + count, never
            // the raw values (deny-list; `key_id` stays off the wire).
            let mut kinds: Vec<&str> = query.keys.iter().map(|(k, _)| k.wire_name()).collect();
            kinds.sort_unstable();
            kinds.dedup();
            mem.set_attribute(telemetry::attr("memory.recall.key_kind", kinds.join(",")));
            mem.set_attribute(telemetry::attr(
                "memory.recall.key_count",
                query.keys.len() as i64,
            ));
            mem.set_status(if result.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.recall failed".into(),
                }
            });
            mem.end();
        }
        result
    }
}

/// The M2 graph reads: one `memkeys.retrieve` (SERVER, op=graph) trace each,
/// delegated to `GraphView` (the substrate records the store-query span and
/// `memkeys.graph.traverse.latency` at its call site, WS-7/ISI-5911). The
/// tenant is SERVER-SET from the verified caller and overwrites any body
/// value — WS-4 Invariant T / ADR-GRAPH tenant grain.
impl MemKeysService {
    fn require_graph(&self) -> Result<&Arc<dyn GraphView>, GraphError> {
        self.graph
            .as_ref()
            .ok_or(GraphError::Invalid("graph projection is not configured"))
    }

    pub async fn traverse(
        &self,
        caller_tenant: &str,
        req: &TraverseReq,
    ) -> Result<TraverseResult, GraphError> {
        let graph = self.require_graph()?;
        let mut req = req.clone();
        req.tenant = caller_tenant.to_string();

        // memory-semconv v0.1.0 (ISI-6216): a graph traversal is a `memory.search`
        // over the graph tier.
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            None,
            None,
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let mut span = telemetry::start_child_span(
            "memkeys.retrieve",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller_tenant.to_string()),
                telemetry::attr("memkeys.retrieval.op", telemetry::RETRIEVAL_OP_GRAPH),
            ],
            &mem_cx,
        );
        let t = std::time::Instant::now();
        let result = graph.traverse(&req).await;
        let mut result_count: u64 = 0;
        match &result {
            Ok(r) => {
                result_count = r.nodes.len() as u64;
                if r.truncated {
                    span.set_attribute(telemetry::attr(
                        "memkeys.graph.truncate.reason",
                        r.reason.as_str(),
                    ));
                }
                span.set_status(Status::Ok);
                self.instruments
                    .candidate_set_size(telemetry::RETRIEVAL_OP_GRAPH, r.nodes.len() as u64);
                // ISI-6251 rev-2: semconv funnel mirror (graph traversal set).
                self.instruments.memory_recall_candidates(
                    telemetry::MEMORY_OP_SEARCH,
                    telemetry::MEMORY_STORE_GRAPH,
                    r.nodes.len() as u64,
                );
            }
            Err(_) => span.set_status(Status::Error {
                description: "graph traverse failed".into(),
            }),
        }
        let secs = t.elapsed().as_secs_f64();
        let outcome = if result.is_ok() {
            telemetry::OUTCOME_SUCCESS
        } else {
            telemetry::OUTCOME_ERROR
        };
        self.instruments
            .retrieve_duration(telemetry::RETRIEVAL_OP_GRAPH, outcome, secs);
        let status = if result.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            status,
            secs,
        );
        if result.is_ok() {
            self.instruments.memory_recall_results(
                telemetry::MEMORY_OP_SEARCH,
                telemetry::MEMORY_STORE_GRAPH,
                result_count,
            );
        }
        span.end();
        {
            let mem = mem_cx.span();
            mem.set_status(if result.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.search failed".into(),
                }
            });
            mem.end();
        }
        result
    }

    pub async fn supersedes(
        &self,
        caller_tenant: &str,
        req: &SupersedesReq,
    ) -> Result<SupersedesResult, GraphError> {
        let graph = self.require_graph()?;
        let mut req = req.clone();
        req.tenant = caller_tenant.to_string();

        // memory-semconv v0.1.0 (ISI-6216): a supersession lookup is a graph read
        // → `memory.search` over the graph tier.
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            None,
            None,
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let mut span = telemetry::start_child_span(
            "memkeys.retrieve",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller_tenant.to_string()),
                telemetry::attr("memkeys.retrieval.op", telemetry::RETRIEVAL_OP_GRAPH),
            ],
            &mem_cx,
        );
        let t = std::time::Instant::now();
        let result = graph.supersedes(&req).await;
        match &result {
            Ok(_) => span.set_status(Status::Ok),
            Err(_) => span.set_status(Status::Error {
                description: "graph supersedes failed".into(),
            }),
        }
        let secs = t.elapsed().as_secs_f64();
        let outcome = if result.is_ok() {
            telemetry::OUTCOME_SUCCESS
        } else {
            telemetry::OUTCOME_ERROR
        };
        self.instruments
            .retrieve_duration(telemetry::RETRIEVAL_OP_GRAPH, outcome, secs);
        let status = if result.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            status,
            secs,
        );
        span.end();
        {
            let mem = mem_cx.span();
            mem.set_status(if result.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.search failed".into(),
                }
            });
            mem.end();
        }
        result
    }

    pub async fn links(
        &self,
        caller_tenant: &str,
        req: &LinksReq,
    ) -> Result<LinksResult, GraphError> {
        let graph = self.require_graph()?;
        let mut req = req.clone();
        req.tenant = caller_tenant.to_string();

        // memory-semconv v0.1.0 (ISI-6216): a links lookup is a graph read →
        // `memory.search` over the graph tier.
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            None,
            None,
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let mut span = telemetry::start_child_span(
            "memkeys.retrieve",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller_tenant.to_string()),
                telemetry::attr("memkeys.retrieval.op", telemetry::RETRIEVAL_OP_GRAPH),
            ],
            &mem_cx,
        );
        let t = std::time::Instant::now();
        let result = graph.links(&req).await;
        match &result {
            Ok(_) => span.set_status(Status::Ok),
            Err(_) => span.set_status(Status::Error {
                description: "graph links failed".into(),
            }),
        }
        let secs = t.elapsed().as_secs_f64();
        let outcome = if result.is_ok() {
            telemetry::OUTCOME_SUCCESS
        } else {
            telemetry::OUTCOME_ERROR
        };
        self.instruments
            .retrieve_duration(telemetry::RETRIEVAL_OP_GRAPH, outcome, secs);
        let status = if result.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_GRAPH,
            status,
            secs,
        );
        span.end();
        {
            let mem = mem_cx.span();
            mem.set_status(if result.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.search failed".into(),
                }
            });
            mem.end();
        }
        result
    }
}

/// Op-4 semantic-search request (§7.4). `scope` is the caller's finer
/// `entity.*` filters, ANDed and translated to a candidate id set; empty scope
/// runs against the whole tenant floor (R6 — `unkeyed` facts included). The
/// tenant floor itself is the authenticated caller's and is never in this
/// struct (§7.4/R6: "never supplied by, nor omittable by, the client").
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub scope: Vec<(EntityKey, String)>,
    /// Generic label scope filters (c2): `scope.entity.labels.<k>=<v>` pairs,
    /// ANDed with `scope` to narrow the candidate id set before the ANN pass.
    pub labels: Vec<(String, String)>,
    pub fact_type: Option<FactType>,
    pub k: usize,
    pub as_of: Option<chrono::DateTime<chrono::Utc>>,
}

impl SearchRequest {
    /// Clamp (§7.4 has no unbounded search): default/ceiling on `k`.
    pub const DEFAULT_K: usize = 10;
    pub const MAX_K: usize = 100;
}

/// One semantic hit (§7.4 response): the authoritative record (hydrated from
/// the FactStore — R1), its fused/similarity score, and `via` provenance (which
/// path surfaced it).
#[derive(Debug, Clone)]
pub struct SemanticHit {
    pub record: FactRecord,
    pub score: f64,
    pub via: Vec<FusionSource>,
}

impl SemanticHit {
    /// The §7.4 response-shape JSON for one hit — the authoritative record
    /// (hydrated from the SoT, R1) + score + `via` provenance. Shared verbatim
    /// by the HTTP and MCP transports (WS-5 §2.3 "byte-for-byte the same").
    pub fn to_wire_json(&self) -> serde_json::Value {
        let entity: serde_json::Map<String, serde_json::Value> = self
            .record
            .entity_keys()
            .resolved_all()
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        serde_json::json!({
            "fact.id": self.record.id,
            "score": self.score,
            "fact.type": self.record.fact_type,
            "fact.subject": self.record.subject,
            "fact.body": self.record.body,
            "entity": entity,
            "event_time": self.record.event_time,
            "provenance": self.record.provenance_principal,
            "via": self.via.first().map(|s| s.as_str()).unwrap_or("fact"),
        })
    }
}

/// Distinct, sorted non-empty `entity.project` values from a set of records —
/// the in-scope project set the context-linter resolver narrows on (ISI-7813).
/// Shared by both transports so the `applicable_linters` block is byte-for-byte
/// identical over HTTP and MCP (WS-5 §2.3).
pub(crate) fn distinct_projects<'a>(
    projects: impl Iterator<Item = Option<&'a str>>,
) -> Vec<String> {
    let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for p in projects.flatten() {
        set.insert(p.to_string());
    }
    set.into_iter().collect()
}

/// Scope of a resolved linter (Golden Path B, ISI-7813). Serializes to the
/// `scope` facet of an `applicable_linters` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinterScope {
    /// Unkeyed tenant-floor rule — always applies.
    Global,
    /// Rule keyed on a project present among the returned facts.
    Context,
}

impl LinterScope {
    pub fn as_str(self) -> &'static str {
        match self {
            LinterScope::Global => "global",
            LinterScope::Context => "context",
        }
    }
}

/// One resolved linter folded into a fetch/search response (ISI-7813,
/// ADR-0004). It is the live-head linter fact plus two resolver-computed
/// conveniences: its [`LinterScope`] and the `severity` lifted out of the rule
/// body for ordering. The rule itself is the fact body — structured JSON when
/// it parses, the raw string otherwise (advisory v1 stores the body opaquely,
/// ADR-0004 §3).
#[derive(Debug, Clone)]
pub struct ResolvedLinter {
    pub scope: LinterScope,
    pub record: FactRecord,
    /// `severity` lifted from the body (`error`|`warn`|`info`); `None` when the
    /// body is not JSON or omits it.
    severity: Option<String>,
}

impl ResolvedLinter {
    /// Order rank for the global-first-then-severity wire order: error < warn <
    /// info < unknown. Lower sorts first.
    fn severity_rank(&self) -> u8 {
        match self.severity.as_deref() {
            Some("error") => 0,
            Some("warn") => 1,
            Some("info") => 2,
            _ => 3,
        }
    }

    /// The `applicable_linters` entry shape. Additive + backward-compatible: a
    /// caller ignoring the block is unaffected. `fact.subject` is the stable
    /// `rule_id` (ADR-0004 §3); `fact.body` is the rule, structured when it
    /// parses so a non-JSON body is never dropped.
    pub fn to_wire_json(&self) -> serde_json::Value {
        let rule: serde_json::Value = serde_json::from_str(&self.record.body)
            .unwrap_or_else(|_| serde_json::Value::String(self.record.body.clone()));
        let entity: serde_json::Map<String, serde_json::Value> = self
            .record
            .entity_keys()
            .resolved_all()
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        serde_json::json!({
            "scope": self.scope.as_str(),
            "severity": self.severity,
            "fact.id": self.record.id,
            "fact.subject": self.record.subject,
            "fact.body": rule,
            "entity": entity,
        })
    }
}

/// M5 retrieval: op-4 semantic search (§7.4) and RRF fusion across the keyed +
/// semantic paths (§7.4 step 3). The tenant floor is SERVER-SET from the
/// verified caller on every call (WS-4 Invariant T / §7.4 R6).
impl MemKeysService {
    /// Golden Path B (ISI-7813, parent ISI-7787) — resolve the
    /// `applicable_linters` block for a read: the union of GLOBAL linters
    /// (tenant floor, always applicable) and CONTEXT linters whose project is
    /// among `projects` (the distinct `entity.project` of the returned facts).
    /// One store round-trip ([`FactStore::list_linters`]) fetches both scopes;
    /// this method de-dups by fact id and imposes the wire order: global first,
    /// then by severity (error → warn → info → unknown), then by `rule_id` for
    /// determinism. Advisory-only v1 — nothing here blocks or enforces, and the
    /// block is additive so callers ignoring it are unaffected.
    ///
    /// ISI-7814 (Golden Path C): the live-head resolution (`as_of = None`) is
    /// served through a short-TTL [`LinterCache`] so the augmented read adds an
    /// in-memory lookup — not a store round-trip — to the common fetch/search.
    /// A historical read (`as_of = Some`) always resolves fresh.
    pub async fn resolve_applicable_linters(
        &self,
        caller_tenant: &str,
        projects: &[String],
        as_of: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<ResolvedLinter>, QueryError> {
        // Only the live head is cacheable: a historical `as_of` is a distinct,
        // rare query whose result must not be keyed by time into the cache.
        let cacheable = as_of.is_none() && self.linter_cache.enabled();
        if cacheable {
            let now = Instant::now();
            if let Some(hit) = self.linter_cache.get(caller_tenant, projects, now) {
                self.instruments.linter_cache_hit();
                return Ok((*hit).clone());
            }
        }
        let linters = self
            .resolve_applicable_linters_uncached(caller_tenant, projects, as_of)
            .await?;
        if cacheable {
            self.instruments.linter_cache_miss();
            self.linter_cache.put(
                caller_tenant,
                projects,
                Arc::new(linters.clone()),
                Instant::now(),
            );
        }
        Ok(linters)
    }

    /// The uncached resolution — one [`FactStore::list_linters`] round-trip plus
    /// the de-dup and global-first-then-severity ordering. Split out so the
    /// cache wrapper in [`resolve_applicable_linters`](Self::resolve_applicable_linters)
    /// stays legible; benches call it directly to measure the cold overhead.
    pub async fn resolve_applicable_linters_uncached(
        &self,
        caller_tenant: &str,
        projects: &[String],
        as_of: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<ResolvedLinter>, QueryError> {
        let rows = self
            .store
            .list_linters(caller_tenant, projects, as_of)
            .await?;
        let mut seen = std::collections::HashSet::new();
        let mut linters: Vec<ResolvedLinter> = rows
            .into_iter()
            .filter(|r| seen.insert(r.id)) // de-dup by fact id
            .map(|record| {
                let scope = if record.keyed {
                    LinterScope::Context
                } else {
                    LinterScope::Global
                };
                let severity = serde_json::from_str::<serde_json::Value>(&record.body)
                    .ok()
                    .and_then(|v| {
                        v.get("severity")
                            .and_then(|s| s.as_str())
                            .map(str::to_string)
                    });
                ResolvedLinter {
                    scope,
                    record,
                    severity,
                }
            })
            .collect();
        linters.sort_by(|a, b| {
            // Global (Context == false) sorts before context (== true).
            (a.scope == LinterScope::Context)
                .cmp(&(b.scope == LinterScope::Context))
                .then_with(|| a.severity_rank().cmp(&b.severity_rank()))
                .then_with(|| a.record.subject.cmp(&b.record.subject))
        });
        Ok(linters)
    }

    /// True when the `memory.semantic` module is wired (embedder + index).
    pub fn semantic_enabled(&self) -> bool {
        self.embedder.is_some() && self.vector.is_some()
    }

    /// Op-4 — semantic search (§7.4). scope → candidate id set → ANN rank (fact
    /// tier) → hydrate authoritative records (R1). Returns
    /// [`QueryError::FeatureDisabled`] (→ 501, §7.4) when the module is off, so
    /// callers degrade gracefully rather than mistaking "disabled" for "empty".
    pub async fn semantic_search(
        &self,
        caller_tenant: &str,
        req: &SearchRequest,
    ) -> Result<Vec<SemanticHit>, QueryError> {
        let (embedder, vector) = match (&self.embedder, &self.vector) {
            (Some(e), Some(v)) => (e, v),
            _ => {
                return Err(QueryError::FeatureDisabled {
                    feature: "memory.semantic",
                })
            }
        };
        let k = req.k.clamp(1, SearchRequest::MAX_K);

        // memory-semconv v0.1.0 (ISI-6216): semantic retrieval is `memory.search`
        // over the vector tier. The outer CLIENT span carries the embedder-model
        // label and the PII-safe `memory.query.length` proxy (a length — never
        // the query text, which stays on the deny-list).
        let embedder_model = telemetry::memory_embedder_model();
        let mem_span = telemetry::start_memory_op_span(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_VECTOR,
            Some(&embedder_model),
            Some(req.query.len()),
        );
        let mem_cx = opentelemetry::Context::current_with_span(mem_span);
        let mut span = telemetry::start_child_span(
            "memkeys.retrieve",
            SpanKind::Server,
            vec![
                telemetry::attr("memkeys.tenant.id", caller_tenant.to_string()),
                telemetry::attr("memkeys.retrieval.op", telemetry::RETRIEVAL_OP_SEMANTIC),
            ],
            &mem_cx,
        );
        let t = Instant::now();
        let result = self
            .semantic_search_inner(caller_tenant, req, k, embedder.as_ref(), vector.as_ref())
            .await;
        let mut result_count: u64 = 0;
        let mut top_similarity: Option<f64> = None;
        match &result {
            Ok(hits) => {
                result_count = hits.len() as u64;
                top_similarity = hits
                    .iter()
                    .map(|h| h.score)
                    .fold(None, |acc, s| Some(acc.map_or(s, |a: f64| a.max(s))));
                span.set_status(Status::Ok);
                self.instruments
                    .candidate_set_size(telemetry::RETRIEVAL_OP_SEMANTIC, hits.len() as u64);
                // ISI-6251 rev-2: semconv funnel mirror. `hits.len()` is the
                // candidate set BEFORE top-k prune → candidates/results ratio.
                self.instruments.memory_recall_candidates(
                    telemetry::MEMORY_OP_SEARCH,
                    telemetry::MEMORY_STORE_VECTOR,
                    hits.len() as u64,
                );
            }
            Err(_) => span.set_status(Status::Error {
                description: "semantic search failed".into(),
            }),
        }
        let secs = t.elapsed().as_secs_f64();
        let outcome = if result.is_ok() {
            telemetry::OUTCOME_SUCCESS
        } else {
            telemetry::OUTCOME_ERROR
        };
        self.instruments
            .retrieve_duration(telemetry::RETRIEVAL_OP_SEMANTIC, outcome, secs);
        // Shared-contract metrics (dual-emit).
        let status = if result.is_ok() {
            telemetry::MEMORY_STATUS_SUCCESS
        } else {
            telemetry::MEMORY_STATUS_ERROR
        };
        self.instruments.memory_operation_duration(
            telemetry::MEMORY_OP_SEARCH,
            telemetry::MEMORY_STORE_VECTOR,
            status,
            secs,
        );
        if result.is_ok() {
            self.instruments.memory_recall_results(
                telemetry::MEMORY_OP_SEARCH,
                telemetry::MEMORY_STORE_VECTOR,
                result_count,
            );
            if let Some(score) = top_similarity {
                self.instruments
                    .memory_recall_top_similarity(telemetry::MEMORY_STORE_VECTOR, score);
            }
        }
        span.end();
        {
            let mem = mem_cx.span();
            // ISI-6251 rev-2: per-span recall funnel on the `memory.search`
            // CLIENT span. Candidate set == returned hits (prune happens inside
            // `semantic_search_inner`'s zero-similarity drop); record returned.
            mem.set_attribute(telemetry::attr(
                "memory.recall.candidates_count",
                result_count as i64,
            ));
            mem.set_attribute(telemetry::attr(
                "memory.recall.results_count",
                result_count as i64,
            ));
            if let Some(score) = top_similarity {
                mem.set_attribute(telemetry::attr("memory.recall.top_similarity", score));
            }
            // Search-key STRUCTURAL attrs only — entity-key KINDS + count from
            // the scope, never the raw values (deny-list; `key_id` stays off).
            if !req.scope.is_empty() {
                let mut kinds: Vec<&str> = req.scope.iter().map(|(k, _)| k.wire_name()).collect();
                kinds.sort_unstable();
                kinds.dedup();
                mem.set_attribute(telemetry::attr("memory.recall.key_kind", kinds.join(",")));
                mem.set_attribute(telemetry::attr(
                    "memory.recall.key_count",
                    req.scope.len() as i64,
                ));
            }
            mem.set_status(if result.is_ok() {
                Status::Ok
            } else {
                Status::Error {
                    description: "memory.search failed".into(),
                }
            });
            mem.end();
        }
        result
    }

    async fn semantic_search_inner(
        &self,
        caller_tenant: &str,
        req: &SearchRequest,
        k: usize,
        embedder: &dyn Embedder,
        vector: &dyn VectorIndex,
    ) -> Result<Vec<SemanticHit>, QueryError> {
        // Step 1 — scope → candidate id set (§7.4). A finer scope runs a keyed
        // fetch to bound the candidate ids; an empty scope is the whole tenant
        // floor (CandidateSet::All). Either way the tenant floor is enforced by
        // `vector.search`, which is the hard boundary.
        // An empty scope is the whole tenant floor (CandidateSet::All, R6 — so
        // `unkeyed` facts stay reachable). `as_of` is NOT dropped here: it is
        // honored on the All path by the vector tier's `ingested_at <= as_of`
        // filter below, so an unscoped `as_of` search is temporally bounded
        // (ISI-6172 / CR ISI-6168 B1), not a silent newer-than-as_of read.
        let candidates = if req.scope.is_empty() && req.labels.is_empty() {
            CandidateSet::All
        } else {
            let kq = KeyedQuery {
                keys: req.scope.clone(),
                labels: req.labels.clone(),
                fact_type: req.fact_type,
                as_of: req.as_of,
                valid: Validity::All, // scope is a candidate filter, not a read
                limit: KeyedQuery::MAX_LIMIT,
            };
            let rows = self.store.fetch_by_keys(caller_tenant, &kq).await?;
            CandidateSet::Only(rows.into_iter().map(|r| r.id).collect())
        };

        // Step 2 — embed the query and ANN-rank the fact tier. Oversample to
        // `recency.candidates` (N, not k): the ANN pass is the HNSW-served
        // cosine top-N pool the hybrid re-rank then re-orders (ADR-0002
        // §Pipeline step 2). N is a recall ceiling — a genuinely-recent fact
        // outside the cosine top-N can't be recovered.
        let qvec = embedder
            .embed(&req.query)
            .await
            .map_err(|e| QueryError::Semantic(e.to_string()))?;
        let scored = vector
            .search(
                caller_tenant,
                &candidates,
                &qvec,
                self.recency.candidates,
                req.as_of,
            )
            .await
            .map_err(|e| QueryError::Semantic(e.to_string()))?;

        // A semantic hit must carry actual signal: drop non-positive cosine
        // similarities (`<= 0` = orthogonal or anti-correlated — no shared
        // direction, not a match). ANN backends return the nearest rows
        // regardless of similarity, so without this filter a zero-signal fact
        // surfaces as a hit and, worse, earns undeserved RRF credit in
        // `fused_search` — which let a single-path keyed fact tie out a genuine
        // cross-path agreement (ISI-6079 / CR ISI-6168 DB suite). Score is
        // cosine similarity on both backends (MemVectorIndex and PgVectorIndex's
        // `1 - (embedding <=> q)`), so the predicate is backend-agnostic. This
        // runs BEFORE the hybrid re-rank (ADR-0002 §Pipeline step 3): re-ranking
        // first would let a high-recency / zero-cosine fact earn recency credit
        // it doesn't deserve — the exact failure this filter exists to prevent.
        let scored: Vec<_> = scored.into_iter().filter(|s| s.score > 0.0).collect();

        // Step 3a — supersession collapse (ISI-6810). The vector tier keeps a
        // superseded head's vector (upsert is idempotent on fact_id, not
        // head-aware), so an ANN hit can resolve to a stale version — and which
        // version ranks higher is phrasing-dependent, so fact-update recall is
        // non-deterministic. Drop ids superseded as of the query's `as_of`
        // using the SoT `supersedes` chain: the deterministic, as-of-aware twin
        // of op 1's `Validity::Current` collapse (so an `as_of` in the old
        // fact's live window still surfaces it — history preserved), not a
        // fuzzy cosine near-dup threshold. Applied to the full candidate pool
        // BEFORE the hybrid re-rank + top-k truncation (step 3b) so a stale
        // version never consumes a k slot a live fact should hold.
        let superseded = self
            .store
            .superseded_ids(
                caller_tenant,
                &scored.iter().map(|s| s.fact_id).collect::<Vec<_>>(),
                req.as_of,
            )
            .await?;
        let scored: Vec<_> = scored
            .into_iter()
            .filter(|s| !superseded.contains(&s.fact_id))
            .collect();

        // Step 3b — hybrid recency+semantic re-rank (ADR-0002, Option A2), then
        // truncate to k. `reference_time = as_of.unwrap_or(now)`: a point-in-
        // time read scores "recent" relative to its historical viewpoint, not
        // wall-clock now (which would collapse every historical fact's decay to
        // ≈0 and silently revert to pure cosine). `now` is computed HERE so the
        // re-ranker stays pure/deterministic. α=1.0 ⇒ pure-cosine order (the
        // kill-switch); the RRF fusion downstream is unchanged.
        let reference_time = req.as_of.unwrap_or_else(chrono::Utc::now);
        let scored = hybrid_rerank(scored, &self.recency, reference_time, k);

        // Step 4 — hydrate authoritative records (R1 resolve-to-ground-truth),
        // preserving ANN rank order. A vanished fact (retention sweep racing
        // the index) is skipped, not an error.
        let mut hits = Vec::with_capacity(scored.len());
        for s in scored {
            if let Some(record) = self.store.get_fact(caller_tenant, s.fact_id).await? {
                // ISI-7813: linters are policy, not recall — keep them OUT of
                // the op-4 ranking path. A linter's body IS embedded (so the
                // resolver's `list_linters` can find global linters), but it
                // must never surface as a recall hit mixed with real facts.
                // The `applicable_linters` block is resolved deterministically
                // by `resolve_applicable_linters`, not from these hits.
                if record.fact_type == FactType::Linter.as_str() {
                    continue;
                }
                hits.push(SemanticHit {
                    record,
                    score: s.score as f64,
                    via: vec![FusionSource::SemanticFact],
                });
            }
        }
        Ok(hits)
    }

    /// Fused retrieval (§7.4 step 3): run the keyed path, the graph-traverse
    /// path, and the semantic path, fuse their ranked id lists with RRF, and
    /// hydrate the top-`k` in fused order. A fact that several paths agree on
    /// ranks highest — the "keyed + traverse + semantic agree" signal. `keyed`,
    /// `traverse`, and `semantic` are each optional; whichever are present
    /// participate. The graph path is skipped when no projection is configured,
    /// and a start node outside the tenant floor (`not_found`) contributes an
    /// empty list rather than failing the fused read; the semantic path is
    /// skipped (not an error) when the module is off — so a keyed-only
    /// deployment still gets a coherent single-path result.
    pub async fn fused_search(
        &self,
        caller_tenant: &str,
        keyed: Option<&KeyedQuery>,
        traverse: Option<&TraverseReq>,
        semantic: Option<&SearchRequest>,
        k: usize,
    ) -> Result<Vec<SemanticHit>, QueryError> {
        let k = k.clamp(1, SearchRequest::MAX_K);
        let mut lists: Vec<RankedList> = Vec::new();
        // Carry hydrated records + per-path score so the fused output needs no
        // second FactStore pass for keyed hits.
        let mut records: std::collections::HashMap<uuid::Uuid, FactRecord> =
            std::collections::HashMap::new();

        if let Some(kq) = keyed {
            let rows = self.fetch_by_keys(caller_tenant, kq).await?;
            lists.push(RankedList::new(
                FusionSource::Keyed,
                rows.iter().map(|r| r.id).collect(),
            ));
            for r in rows {
                records.entry(r.id).or_insert(r);
            }
        }
        if let Some(treq) = traverse {
            if self.graph.is_some() {
                match self.traverse(caller_tenant, treq).await {
                    Ok(result) => {
                        // Fact nodes in BFS order are the graph path's ranked
                        // list; non-fact nodes (entity/a2a) carry no body to
                        // hydrate and don't participate as hits.
                        let ids: Vec<uuid::Uuid> = result
                            .nodes
                            .iter()
                            .filter(|n| n.kind == crate::graph::NodeKind::Fact)
                            .filter_map(|n| crate::graph::parse_node_id(&n.id))
                            .filter_map(|(_, _, local)| uuid::Uuid::parse_str(&local).ok())
                            .collect();
                        lists.push(RankedList::new(FusionSource::Graph, ids));
                        // Opportunistically carry any hydrated records.
                        for n in result.nodes {
                            if let Some(rec) = n.record {
                                records.entry(rec.id).or_insert(rec);
                            }
                        }
                    }
                    // A start node outside the tenant floor is `not_found`
                    // (§3.3) — the graph path contributes nothing, never an
                    // error that would sink the whole fused read.
                    Err(GraphError::NotFound) => {}
                    Err(GraphError::Invalid(reason)) => {
                        return Err(QueryError::Invalid {
                            reason: reason.to_string(),
                        })
                    }
                    Err(e) => return Err(QueryError::Semantic(e.to_string())),
                }
            }
        }
        if let Some(sreq) = semantic {
            if self.semantic_enabled() {
                let hits = self.semantic_search(caller_tenant, sreq).await?;
                lists.push(RankedList::new(
                    FusionSource::SemanticFact,
                    hits.iter().map(|h| h.record.id).collect(),
                ));
                for h in hits {
                    records.entry(h.record.id).or_insert(h.record);
                }
            }
        }

        let fused: Vec<FusedHit> = rrf_fuse(&lists);
        let mut out = Vec::with_capacity(fused.len().min(k));
        for f in fused.into_iter().take(k) {
            let record = match records.get(&f.fact_id) {
                Some(r) => r.clone(),
                // Produced by a path that didn't hydrate it (defensive; both
                // current paths hydrate). Resolve from the store (R1).
                None => match self.store.get_fact(caller_tenant, f.fact_id).await? {
                    Some(r) => r,
                    None => continue,
                },
            };
            out.push(SemanticHit {
                record,
                score: f.score,
                via: f.sources,
            });
        }
        Ok(out)
    }
}

/// Bounded reason enum for the `memkeys.write.rejected` key event
/// (signal-catalog logs.key_events "with reason enum"). The free-text
/// rejection reason is caller response data — only this bounded code is
/// ever emitted into telemetry.
fn rejection_code(reason: &str) -> &'static str {
    if reason.contains("unkeyed") {
        "unkeyed"
    } else if reason.contains("supersedes") {
        "supersedes"
    } else if reason.contains("limit must be") || reason.contains("entity.* key") {
        "query"
    } else {
        "envelope"
    }
}

/// The entity-kind attribute of the envelope's anchor (the kind only — the
/// value is on the deny-list, signal-catalog "never fact content").
fn anchor_kind(envelope: &Envelope) -> &'static str {
    match (
        envelope.source.kind,
        envelope.entity.service.is_some() || envelope.entity.project.is_some(),
    ) {
        (crate::envelope::SourceKind::TelemetryLearning, true)
            if envelope.entity.service.is_some() =>
        {
            "service"
        }
        (crate::envelope::SourceKind::TelemetryLearning, _) => "project",
        (crate::envelope::SourceKind::A2aExchange, _) => "thread",
        _ => "run",
    }
}

fn validate_supersedes_target(
    fact: &ProcessedFact,
    target: &crate::model::FactRecord,
) -> Result<(), IngestError> {
    // §6 stage 3 (§7.6 T3-pin, Q2 unified on H-equality; Q1 corrected a4d3522):
    // "validate the target shares (entity, subject, type)". The supersession
    // grain is the *thing the fact is about* — `entity_identity`, the work-item
    // coordinate `(project, issue, pr)`. An explicit `supersedes` is valid iff
    // the target has the **same entity_identity**, subject, and type. The
    // per-source transport anchors `run`/`thread`/`service` are NOT compared:
    // they are excluded from identity, so sharing only a run/thread/service is
    // not a shared statement (that would re-introduce the cross-run / cross-
    // thread fork the gate removes). Cross-run versioning still works because
    // `run` is excluded on BOTH sides — a later-run decision on the same issue
    // has the same coordinate. Compared normalized so blank == absent.
    fn coord(v: &Option<String>) -> Option<&str> {
        v.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    let same_entity_identity = coord(&fact.entity.project) == coord(&target.entity_project)
        && coord(&fact.entity.issue) == coord(&target.entity_issue)
        && coord(&fact.entity.pr) == coord(&target.entity_pr);
    if !same_entity_identity {
        return Err(IngestError::Rejected {
            reason: "supersedes target does not share the entity_identity (project/issue/pr)"
                .into(),
        });
    }
    if target.subject != fact.subject {
        return Err(IngestError::Rejected {
            reason: "supersedes target does not share the subject".into(),
        });
    }
    if target.fact_type != fact.fact_type.as_str() {
        return Err(IngestError::Rejected {
            reason: "supersedes target does not share the fact type".into(),
        });
    }
    Ok(())
}

fn record_error(span: &mut opentelemetry::global::BoxedSpan, message: String) {
    span.set_status(Status::Error {
        description: message.into(),
    });
}

/// Start a pipeline-stage span around a synchronous stage body, recording the
/// stage attribute (`memkeys.pipeline.stage`) as a child of the ingest span.
fn stage_span<T>(
    stage: &'static str,
    parent: &opentelemetry::Context,
    body: impl FnOnce() -> Result<T, IngestError>,
) -> Result<T, IngestError> {
    let mut span = telemetry::start_child_span(
        stage_span_name(stage),
        SpanKind::Internal,
        vec![telemetry::attr("memkeys.pipeline.stage", stage)],
        parent,
    );
    let result = body();
    match &result {
        Ok(_) => span.set_status(Status::Ok),
        Err(e) => record_error(&mut span, format!("{e}")),
    }
    span.end();
    result
}

/// Like [`stage_span`], but wrapping the async key-stage body (enrichment
/// pivots are resolver lookups). Carries the signal-catalog `memkeys.key`
/// attribute set: `memkeys.pipeline.stage` AND `memkeys.entity.kind`
/// (the kind only — never entity-key values).
async fn key_stage_span<T>(
    entity_kind: &'static str,
    parent: &opentelemetry::Context,
    body: impl std::future::Future<Output = Result<T, IngestError>>,
) -> Result<T, IngestError> {
    let mut span = telemetry::start_child_span(
        stage_span_name(telemetry::PIPELINE_STAGE_KEY),
        SpanKind::Internal,
        vec![
            telemetry::attr("memkeys.pipeline.stage", telemetry::PIPELINE_STAGE_KEY),
            telemetry::attr("memkeys.entity.kind", entity_kind),
        ],
        parent,
    );
    let result = body.await;
    match &result {
        Ok(_) => span.set_status(Status::Ok),
        Err(e) => record_error(&mut span, format!("{e}")),
    }
    span.end();
    result
}

fn stage_span_name(stage: &str) -> &'static str {
    match stage {
        telemetry::PIPELINE_STAGE_NORMALIZE => "memkeys.normalize",
        telemetry::PIPELINE_STAGE_KEY => "memkeys.key",
        telemetry::PIPELINE_STAGE_TEMPORALIZE => "memkeys.temporalize",
        _ => "memkeys.stage",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EntityKey, Validity};

    #[test]
    fn keyed_query_defaults() {
        let q = KeyedQuery {
            keys: vec![(EntityKey::Issue, "i1".into())],
            labels: vec![],
            fact_type: None,
            as_of: None,
            valid: Validity::default(),
            limit: KeyedQuery::DEFAULT_LIMIT,
        };
        assert_eq!(q.valid, Validity::Current);
        assert_eq!(q.limit, 100);
    }

    // --- M5 semantic / fusion ---------------------------------------------

    use crate::memstore::MemStore;
    use crate::model::EntityKeys;
    use crate::semantic::{Embedder, FactVector, HashEmbedder, MemVectorIndex};
    use chrono::Utc;
    use uuid::Uuid;

    fn pf(n: u128, tenant: &str, run: &str, body: &str) -> ProcessedFact {
        ProcessedFact {
            id: Uuid::from_u128(n),
            tenant_id: tenant.into(),
            fact_type: FactType::Decision,
            subject: Some("db".into()),
            body: body.into(),
            body_hash: format!("h{n}"),
            confidence: None,
            supersedes: None,
            event_time: Utc::now(),
            ingested_at: Utc::now(),
            entity: EntityKeys {
                run: Some(run.into()),
                ..Default::default()
            },
            keyed: true,
            provenance_principal: "agent-a".into(),
            provenance_source_kind: "gateway_flush".into(),
            provenance_trace_id: None,
            rejected_hints: vec![],
            attachments: serde_json::Value::Array(vec![]),
        }
    }

    /// Commit a fact to the store AND project its vector (simulates the
    /// stage-5b worker having run; the worker itself is wired in M5 part 2).
    async fn seed(
        store: &MemStore,
        index: &MemVectorIndex,
        embedder: &HashEmbedder,
        f: &ProcessedFact,
    ) {
        store.commit_fact(f).await.unwrap();
        index
            .upsert(&FactVector {
                fact_id: f.id,
                tenant_id: f.tenant_id.clone(),
                embedding: embedder.embed(&f.body).await.unwrap(),
                fact_type: f.fact_type.as_str().into(),
                entity: f.entity.clone(),
                ingested_at: f.ingested_at,
                model_id: embedder.model_id().to_string(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn fetch_min_key_guard_accepts_label_only_rejects_empty() {
        let svc = MemKeysService::new(Arc::new(MemStore::new()));
        let mk = |keys: Vec<(EntityKey, String)>, labels: Vec<(String, String)>| KeyedQuery {
            keys,
            labels,
            fact_type: None,
            as_of: None,
            valid: Validity::Current,
            limit: KeyedQuery::DEFAULT_LIMIT,
        };
        // Neither keys nor labels → rejected.
        assert!(matches!(
            svc.fetch_by_keys("t", &mk(vec![], vec![])).await,
            Err(QueryError::Invalid { .. })
        ));
        // A label filter alone satisfies the >=1-key minimum (c2): the guard
        // passes (empty result from the empty store, not an Invalid error).
        assert!(svc
            .fetch_by_keys("t", &mk(vec![], vec![("wing".into(), "payments".into())]))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn semantic_search_disabled_returns_feature_disabled() {
        let svc = MemKeysService::new(Arc::new(MemStore::new()));
        let req = SearchRequest {
            query: "postgres".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let err = svc.semantic_search("t", &req).await.unwrap_err();
        assert!(matches!(
            err,
            QueryError::FeatureDisabled {
                feature: "memory.semantic"
            }
        ));
    }

    #[tokio::test]
    async fn semantic_search_ranks_relevant_fact_first_and_hydrates() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());
        seed(
            &store,
            &index,
            &embedder,
            &pf(1, "t", "r", "chose postgres for the durable fact store"),
        )
        .await;
        seed(
            &store,
            &index,
            &embedder,
            &pf(
                2,
                "t",
                "r",
                "the react frontend component library was updated",
            ),
        )
        .await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let req = SearchRequest {
            query: "postgres database durability".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let hits = svc.semantic_search("t", &req).await.unwrap();
        assert!(!hits.is_empty());
        // R1: the hit carries the authoritative body hydrated from the store.
        assert_eq!(hits[0].record.id, Uuid::from_u128(1));
        assert!(hits[0].record.body.contains("postgres"));
        assert_eq!(hits[0].via, vec![FusionSource::SemanticFact]);
    }

    /// Golden Path B (ISI-7813) refines ISI-7811's storage round-trip: a global
    /// linter is *policy, not recall*, so it must NOT surface as an op-4 search
    /// hit mixed with real facts — even though its body is embedded (the
    /// resolver relies on that to find it). Seed a global linter whose body is
    /// highly relevant to the query PLUS one ordinary fact; assert the ordinary
    /// fact is the recall hit and the linter is absent from `hits`. The linter
    /// is instead reachable deterministically via the `applicable_linters`
    /// resolver (`resolve_applicable_linters` → `list_linters`), exercised by
    /// `resolve_applicable_linters_*` below.
    #[tokio::test]
    async fn semantic_search_excludes_global_linter_from_recall() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());

        // An unkeyed (global) linter fact: no entity key, fact_type=Linter.
        let mut linter = pf(
            1,
            "t",
            "r",
            "linter rule no-console-log: forbid console.log via regex",
        );
        linter.fact_type = FactType::Linter;
        linter.entity = EntityKeys::default();
        linter.keyed = false;
        linter.subject = Some("no-console-log".into());
        seed(&store, &index, &embedder, &linter).await;
        // An ordinary fact that shares query vocabulary — this is the recall.
        seed(
            &store,
            &index,
            &embedder,
            &pf(2, "t", "r", "console.log regex added to the logger module"),
        )
        .await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let req = SearchRequest {
            query: "console.log regex rule".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let hits = svc.semantic_search("t", &req).await.unwrap();
        assert!(
            hits.iter().all(|h| h.record.fact_type != "linter"),
            "linters are policy, not recall — must be excluded from op-4 hits"
        );
        assert!(
            hits.iter().any(|h| h.record.id == Uuid::from_u128(2)),
            "the ordinary fact is still recalled normally"
        );
    }

    /// Golden Path B (ISI-7813): the resolver returns the union of global
    /// (tenant-floor, unkeyed) and context (keyed on an in-scope project)
    /// linters in one round-trip, de-duped, ordered global-first then by
    /// severity. A context linter for a project NOT in scope is excluded.
    #[tokio::test]
    async fn resolve_applicable_linters_unions_and_orders() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());

        // Global linter, severity=info (should sort first by scope, last by sev).
        let mut g = pf(1, "t", "r", r#"{"rule_id":"g-info","severity":"info"}"#);
        g.fact_type = FactType::Linter;
        g.entity = EntityKeys::default();
        g.keyed = false;
        g.subject = Some("g-info".into());
        seed(&store, &index, &embedder, &g).await;

        // Context linter on proj-a, severity=error.
        let mut c = pf(2, "t", "r", r#"{"rule_id":"c-err","severity":"error"}"#);
        c.fact_type = FactType::Linter;
        c.entity = EntityKeys {
            project: Some("proj-a".into()),
            ..Default::default()
        };
        c.keyed = true;
        c.subject = Some("c-err".into());
        seed(&store, &index, &embedder, &c).await;

        // Context linter on proj-b (NOT in scope) — must be excluded.
        let mut other = pf(3, "t", "r", r#"{"rule_id":"c-other","severity":"error"}"#);
        other.fact_type = FactType::Linter;
        other.entity = EntityKeys {
            project: Some("proj-b".into()),
            ..Default::default()
        };
        other.keyed = true;
        other.subject = Some("c-other".into());
        seed(&store, &index, &embedder, &other).await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let linters = svc
            .resolve_applicable_linters("t", &["proj-a".to_string()], None)
            .await
            .unwrap();

        assert_eq!(linters.len(), 2, "global + in-scope context only");
        assert_eq!(linters[0].scope, LinterScope::Global, "global sorts first");
        assert_eq!(linters[0].record.subject.as_deref(), Some("g-info"));
        assert_eq!(linters[1].scope, LinterScope::Context);
        assert_eq!(linters[1].record.subject.as_deref(), Some("c-err"));
        assert!(
            linters
                .iter()
                .all(|l| l.record.subject.as_deref() != Some("c-other")),
            "an out-of-scope project's linter must not resolve"
        );
    }

    /// Golden Path C (ISI-7814): the live-head resolution is cached per
    /// (tenant, project-set) for the TTL, so a linter stored *after* the first
    /// resolve is not seen until the entry expires — proving the second read
    /// served from cache without a fresh `list_linters`. A `Duration::ZERO` TTL
    /// disables the cache (every read is fresh), and a historical `as_of` read
    /// bypasses the cache entirely.
    #[tokio::test]
    async fn linter_cache_serves_live_head_within_ttl() {
        let store = Arc::new(MemStore::new());

        let mut g1 = pf(1, "t", "r", r#"{"rule_id":"g1","severity":"warn"}"#);
        g1.fact_type = FactType::Linter;
        g1.entity = EntityKeys::default();
        g1.keyed = false;
        g1.subject = Some("g1".into());
        store.commit_fact(&g1).await.unwrap();

        // Default (5 s) cache: first resolve populates the entry.
        let svc = MemKeysService::new(store.clone());
        let first = svc
            .resolve_applicable_linters("t", &[], None)
            .await
            .unwrap();
        assert_eq!(first.len(), 1, "one global linter at first resolve");

        // A second global linter lands AFTER the first resolve cached its set.
        let mut g2 = pf(2, "t", "r", r#"{"rule_id":"g2","severity":"error"}"#);
        g2.fact_type = FactType::Linter;
        g2.entity = EntityKeys::default();
        g2.keyed = false;
        g2.subject = Some("g2".into());
        store.commit_fact(&g2).await.unwrap();

        // Within the TTL the cached (stale) set is served — no store round-trip.
        let cached = svc
            .resolve_applicable_linters("t", &[], None)
            .await
            .unwrap();
        assert_eq!(cached.len(), 1, "live-head read served the cached set");

        // A historical read (`as_of = Some`) bypasses the cache: it sees both.
        let historical = svc
            .resolve_applicable_linters("t", &[], Some(Utc::now() + chrono::Duration::hours(1)))
            .await
            .unwrap();
        assert_eq!(historical.len(), 2, "historical read bypasses the cache");

        // A cache-disabled service (TTL 0) over the same store always resolves
        // fresh — it sees both global linters.
        let fresh_svc = MemKeysService::new(store.clone()).with_linter_cache_ttl(Duration::ZERO);
        let fresh = fresh_svc
            .resolve_applicable_linters("t", &[], None)
            .await
            .unwrap();
        assert_eq!(fresh.len(), 2, "disabled cache resolves fresh every read");
    }

    #[tokio::test]
    async fn fused_search_combines_keyed_and_semantic() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());
        seed(
            &store,
            &index,
            &embedder,
            &pf(1, "t", "r", "chose postgres for the durable fact store"),
        )
        .await;
        seed(
            &store,
            &index,
            &embedder,
            &pf(2, "t", "r", "a different decision about caching"),
        )
        .await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let keyed = KeyedQuery {
            keys: vec![(EntityKey::Run, "r".into())],
            labels: vec![],
            fact_type: None,
            as_of: None,
            valid: Validity::All,
            limit: KeyedQuery::DEFAULT_LIMIT,
        };
        let sem = SearchRequest {
            query: "postgres database durability".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let hits = svc
            .fused_search("t", Some(&keyed), None, Some(&sem), 10)
            .await
            .unwrap();
        // Both facts are keyed on run=r; fact 1 is also the top semantic hit, so
        // cross-path agreement puts it first, surfaced via both paths.
        assert_eq!(hits[0].record.id, Uuid::from_u128(1));
        assert!(hits[0].via.contains(&FusionSource::Keyed));
        assert!(hits[0].via.contains(&FusionSource::SemanticFact));
        assert_eq!(hits.len(), 2, "deduped across the two paths");
    }

    #[tokio::test]
    async fn semantic_search_drops_zero_similarity_hits() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());
        // f1 shares tokens with the query; f2 is orthogonal (cosine 0.0 under
        // HashEmbedder — verified: no shared tokens, no hash collision).
        seed(
            &store,
            &index,
            &embedder,
            &pf(1, "t", "r", "chose postgres for the durable fact store"),
        )
        .await;
        seed(
            &store,
            &index,
            &embedder,
            &pf(2, "t", "r", "the standup meeting was moved to Tuesday"),
        )
        .await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let req = SearchRequest {
            query: "postgres database durability".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let hits = svc.semantic_search("t", &req).await.unwrap();
        // The orthogonal fact must NOT surface — a zero-signal hit would earn
        // undeserved RRF credit in fused_search (ISI-6079 regression guard).
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record.id, Uuid::from_u128(1));
    }

    /// ISI-6810 regression: a fact update (v2 supersedes v1) must make the
    /// semantic path return ONLY the live version. Before the op-4 collapse,
    /// both vectors sat in the index and the query surfaced whichever ANN
    /// ranked higher — non-deterministic fact-update recall (Set B factchange
    /// 0.50 ±0.43). The collapse drops the superseded id deterministically.
    #[tokio::test]
    async fn semantic_search_drops_superseded_fact() {
        let store = Arc::new(MemStore::new());
        let index = Arc::new(MemVectorIndex::new());
        let embedder = Arc::new(HashEmbedder::new());
        // Explicit, distinct ingest times so the as_of leg below is exact.
        let t0 = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let t1 = t0 + chrono::Duration::seconds(10);
        // v1: the old answer. Its tokens overlap the query, so under
        // HashEmbedder it would out-rank v2 for a query phrased like it —
        // exactly the stale-hit case the collapse must defeat.
        let mut v1 = pf(1, "t", "r", "my favorite database is sqlite for storage");
        v1.event_time = t0;
        v1.ingested_at = t0;
        seed(&store, &index, &embedder, &v1).await;
        // v2: the update on the SAME head (same subject "db"), pointing at v1.
        let mut v2 = pf(2, "t", "r", "my favorite database is postgres for storage");
        v2.event_time = t1;
        v2.ingested_at = t1;
        v2.supersedes = Some(v1.id);
        seed(&store, &index, &embedder, &v2).await;

        let svc = MemKeysService::new(store.clone()).with_semantic(embedder.clone(), index.clone());
        let req = SearchRequest {
            query: "my favorite database for storage".into(),
            scope: vec![],
            labels: vec![],
            fact_type: None,
            k: 10,
            as_of: None,
        };
        let hits = svc.semantic_search("t", &req).await.unwrap();
        // Only the live head surfaces; the superseded v1 is dropped.
        assert_eq!(hits.len(), 1, "superseded version must not surface");
        assert_eq!(hits[0].record.id, v2.id);
        assert!(hits[0].record.body.contains("postgres"));

        // History preserved: an as_of BETWEEN the two ingests still surfaces v1
        // (the superseding fact is not yet "known"), so the collapse is
        // as-of-aware, not a destructive delete.
        let between = t0 + chrono::Duration::seconds(5);
        let hist = svc
            .semantic_search(
                "t",
                &SearchRequest {
                    query: "my favorite database for storage".into(),
                    scope: vec![],
                    labels: vec![],
                    fact_type: None,
                    k: 10,
                    as_of: Some(between),
                },
            )
            .await
            .unwrap();
        assert!(
            hist.iter().any(|h| h.record.id == v1.id),
            "as_of before the update must still surface the historical version"
        );
    }
}
