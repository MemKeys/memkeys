//! Minimal stdio JSON-RPC 2.0 MCP server (M3, WS-5).
//!
//! Implements the four MemKeys tools over the Model Context Protocol:
//!   memory_store    → service.ingest()
//!   memory_fetch    → service.fetch_by_keys()
//!   memory_traverse → service.traverse()
//!   memory_search   → service.semantic_search() (op-4, §7.4; feature_disabled
//!                     → isError when memory.semantic is off)
//!
//! The tenant is NOT supplied by the caller (ISI-6148, closes ISI-6134 S1).
//! A single [`Principal`] is bound once at launch from the run token (WS-5
//! §2.1 — the stdio pipe is the trust boundary); every tool call inherits its
//! verified tenant floor (WS-4 Invariant T), and the expiry window is
//! re-checked on each call (F12) so a long-lived process hard-fails
//! `unauthenticated` once the window closes. Admission gates
//! (concurrency shedding, F14 write-size, F15 boundary-probe) wrap every call.
//!
//! Protocol: JSON-RPC 2.0 over stdin/stdout, one request per line, one
//! response per line (newline-delimited). Implements `initialize`,
//! `tools/list`, and `tools/call`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::admission::AdmissionControl;
use crate::auth::{Principal, TokenVerifier};
use crate::envelope::Envelope;
use crate::error::{IngestError, QueryError};
use crate::graph::{
    Direction, EdgeType, GraphError, NodeRef, TraverseReq, DEFAULT_DEADLINE, DEFAULT_FANOUT_CAP,
    DEFAULT_NODE_BUDGET,
};
use crate::model::{EntityKey, FactType, KeyedQuery, Validity};
use crate::service::{distinct_projects, MemKeysService, SearchRequest, SemanticHit};
use crate::telemetry::{self, TRANSPORT_STDIO};
use crate::wire::{ErrorCode, WireError};
use opentelemetry::trace::{FutureExt, Status, TraceContextExt};
use opentelemetry::Context;

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 wire types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Tool descriptors
// ---------------------------------------------------------------------------

fn tool_list() -> Value {
    serde_json::json!({
        "tools": [
            {
                "name": "memory_store",
                "description": "Store a fact envelope in MemKeys. Returns the fact id and resolved entity keys. The tenant floor is derived from the launch-bound principal (§2.1) — never a tool argument.",
                "inputSchema": {
                    "type": "object",
                    "required": ["envelope"],
                    "properties": {
                        "envelope": {"type": "object", "description": "MemKeys fact envelope (§3)"}
                    }
                }
            },
            {
                "name": "memory_fetch",
                "description": "Fetch facts by entity keys. At least one entity.* key is required. The tenant floor is the launch-bound principal's (§2.1). Also returns an additive `applicable_linters` block (global + context linters for the returned facts' projects) unless `applicable_linters` is false (ISI-7813).",
                "inputSchema": {
                    "type": "object",
                    "required": [],
                    "properties": {
                        "entity.project": {"type": "string"},
                        "entity.issue": {"type": "string"},
                        "entity.pr": {"type": "string"},
                        "entity.agent": {"type": "string"},
                        "entity.run": {"type": "string"},
                        "entity.thread": {"type": "string"},
                        "entity.service": {"type": "string"},
                        "type": {"type": "string", "enum": ["decision","outcome","observation","learning","context","linter"]},
                        "as_of": {"type": "string", "description": "RFC3339 point-in-time replay (§7.2)"},
                        "limit": {"type": "integer", "default": 100},
                        "valid": {"type": "string", "enum": ["current","all"], "default": "current"},
                        "applicable_linters": {"type": "boolean", "default": true, "description": "Include the additive applicable_linters block (Golden Path B, ISI-7813). Default on; set false to opt out."}
                    }
                }
            },
            {
                "name": "memory_traverse",
                "description": "Traverse the memory graph from a start node (bounded BFS, §7.3). The tenant floor is the launch-bound principal's (§2.1).",
                "inputSchema": {
                    "type": "object",
                    "required": ["start"],
                    "properties": {
                        "start": {
                            "type": "object",
                            "required": ["kind", "id"],
                            "properties": {
                                "kind": {"type": "string"},
                                "id": {"type": "string"}
                            }
                        },
                        "edges": {"type": "array", "items": {"type": "string"}},
                        "direction": {"type": "string", "enum": ["out","in","both"], "default": "out"},
                        "depth": {"type": "integer", "default": 2},
                        "hydrate": {"type": "boolean", "default": false},
                        "deadline_ms": {"type": "integer", "default": 500}
                    }
                }
            },
            {
                "name": "memory_search",
                "description": "Semantic search over the fact-vector tier (op-4, §7.4). The tenant floor is the launch-bound principal's (§2.1) — never a tool argument. Returns feature_disabled when memory.semantic is off. Linter facts are excluded from recall hits (policy, not recall) and instead returned in an additive `applicable_linters` block unless `applicable_linters` is false (ISI-7813).",
                "inputSchema": {
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {"type": "string"},
                        "scope": {
                            "type": "object",
                            "description": "Finer entity.*/fact.type filters ANDed within the tenant floor (§7.4).",
                            "properties": {
                                "entity.project": {"type": "string"},
                                "entity.issue": {"type": "string"},
                                "entity.pr": {"type": "string"},
                                "entity.agent": {"type": "string"},
                                "entity.run": {"type": "string"},
                                "entity.thread": {"type": "string"},
                                "entity.service": {"type": "string"},
                                "fact.type": {"type": "string", "enum": ["decision","outcome","observation","learning","context","linter"]},
                                "category": {"type": "string"}
                            }
                        },
                        "k": {"type": "integer", "default": 10},
                        "tiers": {"type": "string", "enum": ["auto","fact","digest"], "default": "auto"},
                        "as_of": {"type": "string", "description": "RFC3339 point-in-time scoping (§7.4)"},
                        "applicable_linters": {"type": "boolean", "default": true, "description": "Include the additive applicable_linters block (Golden Path B, ISI-7813). Default on; set false to opt out."}
                    }
                }
            }
        ]
    })
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

async fn dispatch_tool(
    service: &MemKeysService,
    principal: &Principal,
    admission: &AdmissionControl,
    name: &str,
    args: Value,
) -> Result<Value, WireError> {
    match name {
        "memory_store" => tool_store(service, principal, admission, args).await,
        "memory_fetch" => tool_fetch(service, principal, args).await,
        "memory_traverse" => tool_traverse(service, principal, admission, args).await,
        // Op-4 semantic search (§7.4). When `memory.semantic` is off the service
        // returns `feature_disabled`, which maps to an `Err` so the `tools/call`
        // reply carries `isError: true` (parity with HTTP 501, ISI-6134 M2).
        "memory_search" => tool_search(service, principal, args).await,
        other => Err(WireError::new(
            ErrorCode::InvalidArgument,
            format!("unknown tool: {other}"),
        )),
    }
}

async fn tool_store(
    service: &MemKeysService,
    principal: &Principal,
    admission: &AdmissionControl,
    args: Value,
) -> Result<Value, WireError> {
    let envelope: Envelope = serde_json::from_value(args["envelope"].clone()).map_err(|e| {
        WireError::new(ErrorCode::InvalidEnvelope, format!("invalid envelope: {e}"))
    })?;

    // F14 write-size cap BEFORE the pipeline.
    let body_bytes = serde_json::to_vec(&envelope.fact.body)
        .map(|v| v.len())
        .unwrap_or(0);
    admission.check_write_size(body_bytes, envelope.attachments.len())?;

    // The caller context is the VERIFIED principal's tenant/agent (§4 rule 1) —
    // never a tool argument.
    let caller = principal.caller_context();
    let now = chrono::Utc::now();
    match service.ingest(&envelope, &caller, now).await {
        Ok(r) => Ok(serde_json::json!({
            "fact_id": r.fact_id,
            "keyed": r.keyed,
            "entity_keys_resolved": r.entity_keys_resolved
                .into_iter()
                .collect::<HashMap<_, _>>(),
            "duplicate": r.duplicate,
        })),
        Err(IngestError::Rejected { reason }) => Err(WireError::new(
            ErrorCode::InvalidEnvelope,
            format!("rejected: {reason}"),
        )),
        Err(IngestError::Conflict { existing_id }) => Err(WireError::new(
            ErrorCode::Conflict,
            format!("conflict with existing fact {existing_id}"),
        )),
        Err(e) => Err(WireError::new(
            ErrorCode::BackendUnavailable,
            format!("store error: {e}"),
        )),
    }
}

async fn tool_fetch(
    service: &MemKeysService,
    principal: &Principal,
    args: Value,
) -> Result<Value, WireError> {
    let tenant_id = principal.tenant_id.clone();

    const KEY_MAP: &[(&str, EntityKey)] = &[
        ("entity.project", EntityKey::Project),
        ("entity.issue", EntityKey::Issue),
        ("entity.pr", EntityKey::Pr),
        ("entity.agent", EntityKey::Agent),
        ("entity.run", EntityKey::Run),
        ("entity.thread", EntityKey::Thread),
        ("entity.service", EntityKey::Service),
    ];

    let keys: Vec<(EntityKey, String)> = KEY_MAP
        .iter()
        .filter_map(|(name, ek)| args[name].as_str().map(|v| (*ek, v.to_string())))
        .collect();

    // Generic label filters (c2): every `entity.labels.<k>` arg. Rejects a
    // non-string label value (transport parity with HTTP + the scope path),
    // never silently dropping it — a vanished filter would widen the result.
    let mut labels: Vec<(String, String)> = Vec::new();
    if let Some(obj) = args.as_object() {
        for (name, v) in obj {
            if let Some(k) = name.strip_prefix("entity.labels.") {
                let Some(val) = v.as_str() else {
                    return Err(WireError::new(
                        ErrorCode::InvalidArgument,
                        format!("entity.labels.{k} must be a string"),
                    ));
                };
                labels.push((k.to_string(), val.to_string()));
            }
        }
    }

    // §7.2 documents `type`; accept `fact_type` as a legacy alias (ISI-6134 B1).
    let fact_type = match args["type"].as_str().or_else(|| args["fact_type"].as_str()) {
        Some(ft) => Some(
            serde_json::from_value(Value::String(ft.to_string())).map_err(|e| {
                WireError::new(ErrorCode::InvalidArgument, format!("invalid type: {e}"))
            })?,
        ),
        None => None,
    };

    // §7.2 `as_of` point-in-time replay (S1); absent = live head.
    let as_of = match args["as_of"].as_str() {
        Some(ts) => Some(
            chrono::DateTime::parse_from_rfc3339(ts)
                .map_err(|_| {
                    WireError::new(
                        ErrorCode::InvalidArgument,
                        format!("as_of must be RFC3339: {ts}"),
                    )
                })?
                .with_timezone(&chrono::Utc),
        ),
        None => None,
    };

    let limit = args["limit"].as_i64().unwrap_or(KeyedQuery::DEFAULT_LIMIT);
    let valid = match args["valid"].as_str().unwrap_or("current") {
        "all" => Validity::All,
        _ => Validity::Current,
    };

    let query = KeyedQuery {
        keys,
        labels,
        fact_type,
        as_of,
        valid,
        limit,
    };

    // Golden Path B (ISI-7813): fold linters into the read by default; opt out
    // with `applicable_linters: false`. Skip when the caller is itself reading
    // linters (`type: linter`) — that is linter *management*, not the
    // golden-path read, and would recurse into the resolver's own source.
    let want_linters =
        args["applicable_linters"].as_bool().unwrap_or(true) && fact_type != Some(FactType::Linter);

    match service.fetch_by_keys(&tenant_id, &query).await {
        // §7.2/§7.5 response-shape invariant: `{ facts: [ … ] }`, not a bare
        // array — parity with the HTTP surface (ISI-6134 B3).
        Ok(records) => {
            let linters = if want_linters {
                let projects =
                    distinct_projects(records.iter().map(|r| r.entity_project.as_deref()));
                resolve_linters_block(service, &tenant_id, &projects, as_of).await?
            } else {
                None
            };
            let mut body = serde_json::json!({
                "facts": serde_json::to_value(records).unwrap_or(Value::Array(vec![])),
            });
            if let Some(linters) = linters {
                body["applicable_linters"] = linters;
            }
            Ok(body)
        }
        Err(QueryError::Invalid { reason }) => Err(WireError::new(
            ErrorCode::InvalidArgument,
            format!("invalid query: {reason}"),
        )),
        Err(e) => Err(WireError::new(
            ErrorCode::BackendUnavailable,
            format!("store error: {e}"),
        )),
    }
}

/// Resolve the `applicable_linters` wire block (ISI-7813): global linters
/// (always) + context linters for `projects`, ordered global-first then by
/// severity. A resolver store error is surfaced (never a silently-dropped
/// block) so an opted-in caller sees the failure rather than a false "no
/// linters apply". Returns the JSON array value to splice into the response.
async fn resolve_linters_block(
    service: &MemKeysService,
    tenant_id: &str,
    projects: &[String],
    as_of: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<Value>, WireError> {
    match service
        .resolve_applicable_linters(tenant_id, projects, as_of)
        .await
    {
        Ok(linters) => Ok(Some(Value::Array(
            linters.iter().map(|l| l.to_wire_json()).collect(),
        ))),
        Err(e) => Err(WireError::new(
            ErrorCode::BackendUnavailable,
            format!("linter resolve error: {e}"),
        )),
    }
}

async fn tool_traverse(
    service: &MemKeysService,
    principal: &Principal,
    admission: &AdmissionControl,
    args: Value,
) -> Result<Value, WireError> {
    let tenant_id = principal.tenant_id.clone();

    let start: NodeRef = serde_json::from_value(args["start"].clone())
        .map_err(|e| WireError::new(ErrorCode::InvalidArgument, format!("invalid start: {e}")))?;

    let edges: Vec<EdgeType> = if let Some(arr) = args["edges"].as_array() {
        arr.iter()
            .filter_map(|v| v.as_str().and_then(EdgeType::parse))
            .collect()
    } else {
        vec![]
    };

    // §7.3 documents `direction`; accept `dir` as a legacy alias (ISI-6134 B2).
    let dir: Direction =
        if let Some(s) = args["direction"].as_str().or_else(|| args["dir"].as_str()) {
            serde_json::from_value(Value::String(s.to_string())).map_err(|e| {
                WireError::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid direction: {e}"),
                )
            })?
        } else {
            Direction::default()
        };

    let depth = args["depth"].as_u64().map(|d| d as u8).unwrap_or(2);
    let hydrate = args["hydrate"].as_bool().unwrap_or(false);
    let deadline_ms = args["deadline_ms"]
        .as_u64()
        .unwrap_or(DEFAULT_DEADLINE.as_millis() as u64);

    let req = TraverseReq {
        tenant: tenant_id.clone(),
        project: None,
        start,
        edges,
        dir,
        depth,
        deadline: Duration::from_millis(deadline_ms),
        hydrate,
        fanout_cap: DEFAULT_FANOUT_CAP,
        node_budget: DEFAULT_NODE_BUDGET,
    };

    match service.traverse(&tenant_id, &req).await {
        Ok(result) => Ok(serde_json::to_value(result).unwrap()),
        // F15: a boundary-crossing lookup is `not_found` (§3.3); record the miss
        // so a principal over its probe budget is throttled `rate_limited`
        // instead of getting an unlimited existence oracle.
        Err(GraphError::NotFound) => {
            let now = chrono::Utc::now().timestamp();
            match admission.record_boundary_miss(&tenant_id, now) {
                Ok(()) => Err(WireError::new(ErrorCode::NotFound, "not found")),
                Err(throttle) => Err(throttle),
            }
        }
        Err(GraphError::Invalid(msg)) => Err(WireError::new(
            ErrorCode::InvalidArgument,
            format!("invalid request: {msg}"),
        )),
        Err(e) => Err(WireError::new(
            ErrorCode::BackendUnavailable,
            format!("store error: {e}"),
        )),
    }
}

async fn tool_search(
    service: &MemKeysService,
    principal: &Principal,
    args: Value,
) -> Result<Value, WireError> {
    let tenant_id = principal.tenant_id.clone();

    let query = args["query"]
        .as_str()
        .ok_or_else(|| WireError::new(ErrorCode::InvalidArgument, "query is required"))?
        .to_string();

    // §7.4 `scope` is a nested object of `entity.*` + `fact.type` (+ `category`,
    // an M6 facet reserved for later). Unknown scope keys are rejected.
    const KEY_MAP: &[(&str, EntityKey)] = &[
        ("entity.project", EntityKey::Project),
        ("entity.issue", EntityKey::Issue),
        ("entity.pr", EntityKey::Pr),
        ("entity.agent", EntityKey::Agent),
        ("entity.run", EntityKey::Run),
        ("entity.thread", EntityKey::Thread),
        ("entity.service", EntityKey::Service),
    ];
    let mut scope: Vec<(EntityKey, String)> = Vec::new();
    let mut labels: Vec<(String, String)> = Vec::new();
    let mut fact_type: Option<FactType> = None;
    if let Some(obj) = args["scope"].as_object() {
        for (k, v) in obj {
            // A non-string scope value is rejected, never silently skipped: HTTP
            // types `scope` as a string→string map and rejects these, so a
            // dropped value here would silently WIDEN the within-tenant result
            // set (the narrowing filter vanishes) with no caller signal. Reject
            // for transport parity (ISI-6172 NB2 / CR ISI-6168).
            let Some(val) = v.as_str() else {
                return Err(WireError::new(
                    ErrorCode::InvalidArgument,
                    format!("scope value for '{k}' must be a string"),
                ));
            };
            if let Some((_, ek)) = KEY_MAP.iter().find(|(name, _)| name == k) {
                scope.push((*ek, val.to_string()));
            } else if let Some(label_key) = k.strip_prefix("entity.labels.") {
                // Generic label scope filter (c2): `scope.entity.labels.<k>`.
                labels.push((label_key.to_string(), val.to_string()));
            } else if k == "fact.type" || k == "type" {
                fact_type = Some(
                    serde_json::from_value(Value::String(val.to_string())).map_err(|_| {
                        WireError::new(
                            ErrorCode::InvalidArgument,
                            format!("unknown fact.type: {val}"),
                        )
                    })?,
                );
            } else if k == "category" {
                continue; // D4 facet — M6 surface, accept-but-unenforced.
            } else {
                return Err(WireError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown scope key: {k}"),
                ));
            }
        }
    }

    let as_of = match args["as_of"].as_str() {
        Some(ts) => Some(
            chrono::DateTime::parse_from_rfc3339(ts)
                .map_err(|_| {
                    WireError::new(
                        ErrorCode::InvalidArgument,
                        format!("as_of must be RFC3339: {ts}"),
                    )
                })?
                .with_timezone(&chrono::Utc),
        ),
        None => None,
    };
    let k = args["k"]
        .as_u64()
        .map(|k| k as usize)
        .unwrap_or(SearchRequest::DEFAULT_K);
    // `tiers=digest` degrades to the fact tier with a warning (parity with the
    // HTTP warning header, §7.4) — never a 501.
    let digest_requested = args["tiers"].as_str() == Some("digest");

    let req = SearchRequest {
        query,
        scope,
        labels,
        fact_type,
        k,
        as_of,
    };

    // Golden Path B (ISI-7813): fold linters into the read by default; opt out
    // with `applicable_linters: false`. Skip when the search is itself scoped
    // to linters (`fact.type: linter`) — linter management, not the read.
    let want_linters = args["applicable_linters"].as_bool().unwrap_or(true)
        && req.fact_type != Some(FactType::Linter);

    match service.semantic_search(&tenant_id, &req).await {
        Ok(hits) => {
            let mut body = serde_json::json!({
                "hits": hits.iter().map(SemanticHit::to_wire_json).collect::<Vec<_>>(),
            });
            if want_linters {
                // Context scope narrows on the projects of the recall hits (R6:
                // the returned facts' resolved `entity.project`), unioned with
                // the always-applicable global linters.
                let projects =
                    distinct_projects(hits.iter().map(|h| h.record.entity_project.as_deref()));
                if let Some(linters) =
                    resolve_linters_block(service, &tenant_id, &projects, as_of).await?
                {
                    body["applicable_linters"] = linters;
                }
            }
            if digest_requested {
                body["warnings"] = serde_json::json!([
                    "digest tier unavailable (memory.semantic.digest off); served fact tier"
                ]);
            }
            Ok(body)
        }
        // §7.4: semantic module off → `feature_disabled` (→ isError:true,
        // parity with HTTP 501), never a silent empty result.
        Err(QueryError::FeatureDisabled { feature }) => Err(WireError::new(
            ErrorCode::FeatureDisabled,
            format!("semantic module disabled: {feature}"),
        )),
        Err(QueryError::Invalid { reason }) => Err(WireError::new(
            ErrorCode::InvalidArgument,
            format!("invalid query: {reason}"),
        )),
        Err(e) => Err(WireError::new(
            ErrorCode::BackendUnavailable,
            format!("semantic search error: {e}"),
        )),
    }
}

// ---------------------------------------------------------------------------
// MCP stdio loop
// ---------------------------------------------------------------------------

/// Run the MCP stdio server until stdin closes. Blocks; call from a dedicated
/// `tokio::task::spawn_blocking` or a separate tokio task using
/// `BufReader<tokio::io::Stdin>`.
///
/// `verifier` carries the launch-bound principal (§2.1): stdio binds ONE
/// [`StaticVerifier`] at launch, and every `tools/call` re-verifies it to
/// enforce the expiry window (F12). `admission` applies the shared
/// self-protection gates.
pub async fn run_stdio(
    service: Arc<MemKeysService>,
    verifier: Arc<dyn TokenVerifier>,
    admission: Arc<AdmissionControl>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(e) => {
                tracing::error!(target: "memkeys", "mcp stdin read error: {e}");
                break;
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // JSON-RPC 2.0: notifications (no `id`) get no reply at all — `handle_line`
        // returns `None` for them, and we write nothing (ISI-6134 B4).
        let Some(response) = handle_line(&service, &*verifier, &admission, trimmed).await else {
            continue;
        };
        let mut out = serde_json::to_string(&response).unwrap_or_else(|_| {
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"serialize error"}}"#
                .to_string()
        });
        out.push('\n');
        if let Err(e) = stdout.write_all(out.as_bytes()).await {
            tracing::error!(target: "memkeys", "mcp stdout write error: {e}");
            break;
        }
        let _ = stdout.flush().await;
    }
}

async fn handle_line(
    service: &MemKeysService,
    verifier: &dyn TokenVerifier,
    admission: &AdmissionControl,
    line: &str,
) -> Option<JsonRpcResponse> {
    let req: JsonRpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        // A malformed line can't be told apart from a notification, so JSON-RPC
        // 2.0 requires a parse-error reply with null id.
        Err(_) => {
            return Some(JsonRpcResponse::err(Value::Null, -32700, "parse error"));
        }
    };

    // JSON-RPC 2.0: a request with no `id` is a notification — the server MUST
    // NOT reply, not even with method-not-found (ISI-6134 B4).
    let id = match req.id.clone() {
        Some(id) => id,
        None => return None,
    };

    Some(match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            serde_json::json!({
                "protocolVersion": "2024-11-05",
                "serverInfo": {
                    "name": "memkeys",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "tools": {}
                }
            }),
        ),

        "tools/list" => JsonRpcResponse::ok(id, tool_list()),

        "tools/call" => {
            let tool_name = match req.params["name"].as_str() {
                Some(n) => n.to_string(),
                None => {
                    return Some(JsonRpcResponse::err(id, -32602, "missing tool name"));
                }
            };
            let arguments = req.params["arguments"].clone();

            // Gate 1 (concurrency shedding): take an in-flight permit; a
            // saturated server sheds `rate_limited` rather than piling up work.
            // The guard releases on scope exit.
            let _admit = match admission.try_admit() {
                Ok(g) => g,
                Err(e) => return Some(tool_error_reply(id, e)),
            };

            // Principal binding (§2.1): re-verify the launch-bound principal on
            // every call so the expiry window is enforced (F12). The token value
            // is irrelevant for stdio (the pipe is the trust boundary) — the
            // `StaticVerifier` ignores it and only checks the window.
            let now = chrono::Utc::now().timestamp();
            let principal = match verifier.verify("", now) {
                Ok(p) => p,
                Err(e) => return Some(tool_error_reply(id, e)),
            };

            // ISI-6134 B2: one SERVER span per `tools/call` carrying the
            // transport surface (stdio) + tool name. Attaching its context
            // makes the service's ingest/retrieve spans nest beneath it (they
            // parent to the current context on their first synchronous poll).
            let span = telemetry::transport_span(
                "memkeys.mcp.tool_call",
                TRANSPORT_STDIO,
                Some(&tool_name),
            );
            // `with_context` attaches `cx` for each poll of the dispatch future
            // WITHOUT holding a thread-local `ContextGuard` across `.await` —
            // the guard is `!Send` and would make `run_stdio`'s spawned future
            // `!Send` (telemetry.rs §doc). The service's ingest/retrieve spans
            // still nest beneath `cx` because they read the active context on
            // their first synchronous poll.
            let cx = Context::current_with_span(span);
            let outcome = dispatch_tool(service, &principal, admission, &tool_name, arguments)
                .with_context(cx.clone())
                .await;
            cx.span().set_status(match &outcome {
                Ok(_) => Status::Ok,
                Err(_) => Status::Error {
                    description: "tool call failed".into(),
                },
            });
            cx.span().end();

            match outcome {
                Ok(result) => JsonRpcResponse::ok(
                    id,
                    serde_json::json!({
                        "content": [{"type": "text", "text": result.to_string()}]
                    }),
                ),
                Err(e) => tool_error_reply(id, e),
            }
        }

        _ => JsonRpcResponse::err(id, -32601, format!("method not found: {}", req.method)),
    })
}

/// Render a [`WireError`] as an MCP `tools/call` error result. Per the ISI-6134
/// M2 decision an errored tool call is an `Ok` JSON-RPC reply carrying
/// `isError: true`; the content text is the WS-5 §7 error body (JSON) so the
/// client reads a stable `code`/`retriable`, matching the HTTP surface.
fn tool_error_reply(id: Value, err: WireError) -> JsonRpcResponse {
    let text =
        serde_json::to_string(&err).unwrap_or_else(|_| format!("{{\"code\":\"{}\"}}", err.code));
    JsonRpcResponse::ok(
        id,
        serde_json::json!({
            "content": [{"type": "text", "text": text}],
            "isError": true
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StaticVerifier;
    use crate::memstore::MemStore;

    fn service() -> Arc<MemKeysService> {
        Arc::new(MemKeysService::new(Arc::new(MemStore::new())))
    }

    /// A launch-bound principal for tenant `t` whose window closes at `exp`.
    fn verifier(tenant: &str, exp: i64) -> Arc<dyn TokenVerifier> {
        Arc::new(StaticVerifier::new(Principal {
            tenant_id: tenant.to_string(),
            agent_id: "stdio-agent".to_string(),
            run_id: Some("run-1".to_string()),
            expires_at: exp,
            trace_id: None,
        }))
    }

    fn admission() -> Arc<AdmissionControl> {
        Arc::new(AdmissionControl::with_defaults())
    }

    #[tokio::test]
    async fn notification_gets_no_reply() {
        let svc = service();
        // No `id` → JSON-RPC notification → server MUST NOT reply (ISI-6134 B4),
        // not even with method-not-found.
        let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(
            handle_line(&svc, &*verifier("t", i64::MAX), &admission(), notif)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn request_with_id_gets_a_reply() {
        let svc = service();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let resp = handle_line(&svc, &*verifier("t", i64::MAX), &admission(), req)
            .await
            .expect("request must get a reply");
        assert_eq!(resp.id, serde_json::json!(1));
        assert!(resp.result.is_some());
    }

    #[tokio::test]
    async fn parse_error_still_replies_with_null_id() {
        let svc = service();
        // A malformed line is indistinguishable from a notification, so JSON-RPC
        // requires a parse-error reply with null id.
        let resp = handle_line(&svc, &*verifier("t", i64::MAX), &admission(), "not json")
            .await
            .expect("parse error replies");
        assert_eq!(resp.id, Value::Null);
        assert!(resp.error.is_some());
    }

    #[tokio::test]
    async fn tool_call_past_expiry_window_is_unauthenticated() {
        let svc = service();
        // The launch window has already closed (exp=1000, now >> that): every
        // tool call hard-fails `unauthenticated` (F12) — no fetch runs.
        let req = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.issue":"I1"}}}"#;
        let resp = handle_line(&svc, &*verifier("t", 1000), &admission(), req)
            .await
            .expect("a request gets a reply");
        let result = resp.result.expect("errored tool call is an Ok reply");
        assert_eq!(result["isError"], serde_json::json!(true));
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("unauthenticated"),
            "expired window must surface `unauthenticated`, got: {text}"
        );
    }

    #[tokio::test]
    async fn fetch_uses_bound_tenant_not_a_client_arg() {
        let svc = service();
        // No `tenant_id` arg is supplied; the fetch runs against the bound
        // principal's tenant and returns an (empty) `{facts:[]}` success — proof
        // the tenant floor comes from the principal, not the call.
        let req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.issue":"I1"}}}"#;
        let resp = handle_line(&svc, &*verifier("tenant-a", i64::MAX), &admission(), req)
            .await
            .expect("a request gets a reply");
        let result = resp.result.expect("ok reply");
        assert!(result.get("isError").is_none(), "should succeed: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("facts"), "got: {text}");
    }

    fn service_semantic() -> Arc<MemKeysService> {
        use crate::semantic::{HashEmbedder, MemVectorIndex};
        Arc::new(
            MemKeysService::new(Arc::new(MemStore::new())).with_semantic(
                Arc::new(HashEmbedder::new()),
                Arc::new(MemVectorIndex::new()),
            ),
        )
    }

    /// ADR-0003 `task_state` resume convention (ISI-6808): a crew agent saves its
    /// working state as a `telemetry_learning` fact typed `context`, anchored on the
    /// relaunch-stable `entity.service` (the crew session) + `entity.project`, then on
    /// relaunch restores it with a plain `memory_fetch` — no new tool, no server
    /// change. `telemetry_learning` is the only source whose required anchor
    /// (service/project) survives a relaunch; `gateway_flush`/`run_settle` require
    /// `entity.run`, which is a fresh id every launch (pipeline.rs §3.1 matrix).
    /// Newest-first ordering means a re-save on suspend is the record a `limit:1`
    /// restore recovers, so the agent resumes where it left off, not from stale state.
    #[tokio::test]
    async fn task_state_round_trips_and_newest_wins() {
        let svc = service();
        let v = &*verifier("tenant-crew", i64::MAX);

        // Suspend #1: save task_state v1 (earlier event_time via emitted_at).
        let save_v1 = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_store","arguments":{"envelope":{
            "source":{"kind":"telemetry_learning","emitted_at":"2026-01-01T00:00:00Z"},
            "entity":{"service":"crew-session-42","project":"setb-scenario"},
            "fact":{"type":"context","subject":"task_state:analyst","body":{"task_title":"audit logs","next_step":"STEP_A_read_access_log"}}
        }}}}"#;
        let r = handle_line(&svc, v, &admission(), save_v1)
            .await
            .expect("reply");
        assert!(
            r.result.as_ref().unwrap().get("isError").is_none(),
            "v1 store: {:?}",
            r.result
        );

        // Suspend #2: save task_state v2 (later event_time) — same service + subject.
        let save_v2 = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_store","arguments":{"envelope":{
            "source":{"kind":"telemetry_learning","emitted_at":"2026-01-02T00:00:00Z"},
            "entity":{"service":"crew-session-42","project":"setb-scenario"},
            "fact":{"type":"context","subject":"task_state:analyst","body":{"task_title":"audit logs","next_step":"STEP_B_write_findings"}}
        }}}}"#;
        let r = handle_line(&svc, v, &admission(), save_v2)
            .await
            .expect("reply");
        assert!(
            r.result.as_ref().unwrap().get("isError").is_none(),
            "v2 store: {:?}",
            r.result
        );

        // Relaunch: restore = fetch newest context fact on the stable service anchor.
        let restore = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.service":"crew-session-42","type":"context","limit":1}}}"#;
        let resp = handle_line(&svc, v, &admission(), restore)
            .await
            .expect("reply");
        let result = resp.result.expect("ok reply");
        assert!(
            result.get("isError").is_none(),
            "restore should succeed: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        // The restored record is the latest suspend (v2), not the stale v1 —
        // the agent resumes from where it actually left off.
        assert!(
            text.contains("STEP_B_write_findings"),
            "restore must recover newest state, got: {text}"
        );
        assert!(
            !text.contains("STEP_A_read_access_log"),
            "stale v1 must not be the restored state, got: {text}"
        );
    }

    /// ADR-0006 execution-memory seam (ISI-8603): the generalized `exec:<actor>`
    /// keyset. A Substrate actor's `checkpoint` entry is a `telemetry_learning`
    /// fact typed `context`, subject `exec:<actor>:checkpoint`, anchored on the
    /// relaunch-stable `entity.service` (the Substrate session). `Resume` is the
    /// same newest-first `memory_fetch` ADR-0003 blessed — proving the frozen port
    /// rides the existing store/fetch mechanics with zero server change, and that
    /// a relaunched actor recovers its NEWEST checkpoint, not a stale one.
    #[tokio::test]
    async fn exec_checkpoint_resume_recovers_newest() {
        let svc = service();
        let v = &*verifier("tenant-substrate", i64::MAX);

        // Dispatch #1: planner checkpoints v1 (earlier event_time).
        let cp_v1 = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory_store","arguments":{"envelope":{
            "source":{"kind":"telemetry_learning","emitted_at":"2026-12-01T00:00:00Z"},
            "entity":{"service":"substrate-sess-7","project":"ctremixer"},
            "fact":{"type":"context","subject":"exec:planner:checkpoint","body":{"next_step":"DRAFT_outline"}}
        }}}}"#;
        let r = handle_line(&svc, v, &admission(), cp_v1)
            .await
            .expect("reply");
        assert!(
            r.result.as_ref().unwrap().get("isError").is_none(),
            "checkpoint v1 store: {:?}",
            r.result
        );

        // Dispatch #2 (after relaunch): planner checkpoints v2 — same service + subject.
        let cp_v2 = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_store","arguments":{"envelope":{
            "source":{"kind":"telemetry_learning","emitted_at":"2026-12-02T00:00:00Z"},
            "entity":{"service":"substrate-sess-7","project":"ctremixer"},
            "fact":{"type":"context","subject":"exec:planner:checkpoint","body":{"next_step":"WRITE_sections"}}
        }}}}"#;
        let r = handle_line(&svc, v, &admission(), cp_v2)
            .await
            .expect("reply");
        assert!(
            r.result.as_ref().unwrap().get("isError").is_none(),
            "checkpoint v2 store: {:?}",
            r.result
        );

        // Resume: fetch newest context facts on the stable session anchor. The port
        // selects the newest row whose subject is the actor's checkpoint subject.
        let resume = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.service":"substrate-sess-7","type":"context","limit":16}}}"#;
        let resp = handle_line(&svc, v, &admission(), resume)
            .await
            .expect("reply");
        let result = resp.result.expect("ok reply");
        assert!(
            result.get("isError").is_none(),
            "resume should succeed: {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("exec:planner:checkpoint"),
            "resume must carry the exec checkpoint subject, got: {text}"
        );
        // Resume relies on newest-first ordering: the port picks the FIRST row
        // matching the actor's checkpoint subject. v2 (WRITE_sections) must sort
        // ahead of the stale v1 (DRAFT_outline), so the actor resumes from v2.
        let newest = text
            .find("WRITE_sections")
            .expect("newest checkpoint present");
        let stale = text.find("DRAFT_outline").expect("history still queryable");
        assert!(
            newest < stale,
            "resume must recover the NEWEST checkpoint first (newest-first), got: {text}"
        );
    }

    #[tokio::test]
    async fn search_feature_disabled_is_iserror_when_module_off() {
        let svc = service();
        // No semantic module → op-4 is `feature_disabled`, surfaced as an
        // errored tool call (isError:true), parity with the HTTP 501 (§7.4).
        let req = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_search","arguments":{"query":"postgres"}}}"#;
        let resp = handle_line(&svc, &*verifier("t", i64::MAX), &admission(), req)
            .await
            .expect("a request gets a reply");
        let result = resp.result.expect("errored tool call is an Ok reply");
        assert_eq!(result["isError"], serde_json::json!(true));
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("feature_disabled"), "got: {text}");
    }

    #[tokio::test]
    async fn search_runs_when_module_on() {
        let svc = service_semantic();
        // Module on, empty index → a successful `{hits:[]}` reply (proof op-4 is
        // wired, not the old 501 stub). Tenant floor comes from the principal.
        let req = r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"memory_search","arguments":{"query":"postgres","k":5}}}"#;
        let resp = handle_line(&svc, &*verifier("tenant-a", i64::MAX), &admission(), req)
            .await
            .expect("a request gets a reply");
        let result = resp.result.expect("ok reply");
        assert!(result.get("isError").is_none(), "should succeed: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("hits"), "got: {text}");
    }

    // --- Golden Path A: linter data model + storage (ISI-7811) -------------

    /// The canonical MemKeys-native linter rule body (ADR-0004): the rule lives
    /// in the structured `fact.body`, `fact.subject` is the stable `rule_id`.
    fn linter_envelope(rule_id: &str, project: Option<&str>) -> Value {
        let mut entity = serde_json::Map::new();
        if let Some(p) = project {
            entity.insert("project".into(), Value::String(p.into()));
        }
        // A context linter uses `entity.project`; a global linter carries NO
        // entity key (unkeyed, tenant floor). Both ride the `telemetry_learning`
        // source kind — the only kind whose anchor rule tolerates an unkeyed
        // fact (pipeline.rs §3.1).
        serde_json::json!({
            "source": { "kind": "telemetry_learning", "emitted_at": "2026-11-25T10:00:00Z" },
            "entity": entity,
            "fact": {
                "type": "linter",
                "subject": rule_id,
                "body": {
                    "rule_id": rule_id,
                    "title": "No console.log in committed code",
                    "severity": "warn",
                    "enabled": true,
                    "scope": { "language": "typescript", "path": "src/**" },
                    "match": { "kind": "regex", "pattern": "console\\.log\\(" },
                    "source": "memkeys"
                }
            }
        })
    }

    fn store_line(envelope: &Value, id: i64) -> String {
        serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "memory_store", "arguments": { "envelope": envelope } }
        }))
        .unwrap()
    }

    /// A project-scoped (context) linter round-trips through the four-op surface:
    /// stored via `memory_store` (keyed on `entity.project`), read back via op-1
    /// `memory_fetch` with `entity.project` + `type: linter`. This is the keyed
    /// Golden-Path read the resolver children use for a project's linter set.
    #[tokio::test]
    async fn linter_context_scoped_round_trips_store_and_fetch() {
        let svc = service();
        let v = &*verifier("tenant-lint", i64::MAX);

        let env = linter_envelope("no-console-log", Some("proj-alpha"));
        let r = handle_line(&svc, v, &admission(), &store_line(&env, 1))
            .await
            .expect("reply");
        let stored = r.result.unwrap();
        assert!(stored.get("isError").is_none(), "store: {stored}");
        // A project anchor makes the linter keyed.
        assert_eq!(
            stored["content"][0]["text"]
                .as_str()
                .map(|t| t.contains("\"keyed\":true")),
            Some(true),
            "context linter must be keyed, got: {stored}"
        );

        // Read back via op-1 keyed fetch, narrowed to the linter type.
        let fetch = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.project":"proj-alpha","type":"linter"}}}"#;
        let resp = handle_line(&svc, v, &admission(), fetch)
            .await
            .expect("reply");
        let result = resp.result.expect("ok reply");
        assert!(result.get("isError").is_none(), "fetch: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("no-console-log"),
            "rule must round-trip, got: {text}"
        );
        assert!(
            text.contains("\"linter\""),
            "fact_type must be linter, got: {text}"
        );

        // The type filter is real: fetching a different type returns no linter.
        let other = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.project":"proj-alpha","type":"decision"}}}"#;
        let resp = handle_line(&svc, v, &admission(), other)
            .await
            .expect("reply");
        let text = resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            !text.contains("no-console-log"),
            "type filter must exclude it, got: {text}"
        );
    }

    /// A global linter carries NO `entity.*` key, so `memory_store` must persist
    /// it unkeyed (tenant floor). The resolver read path that surfaces unkeyed
    /// linters as `applicable_linters` is covered at the service layer
    /// (`service::tests::resolve_applicable_linters_unions_and_orders`), where
    /// the store is seedable in-process.
    #[tokio::test]
    async fn linter_global_stored_unkeyed_via_store() {
        let svc = service();
        let v = &*verifier("tenant-lint", i64::MAX);

        let env = linter_envelope("no-unsafe-eval", None);
        let r = handle_line(&svc, v, &admission(), &store_line(&env, 1))
            .await
            .expect("reply");
        let stored = r.result.unwrap();
        assert!(stored.get("isError").is_none(), "store: {stored}");
        let text = stored["content"][0]["text"].as_str().unwrap();
        // No entity key → unkeyed (global), stored over telemetry_learning (the
        // only source kind whose anchor rule tolerates an unkeyed fact).
        assert!(
            text.contains("\"keyed\":false"),
            "global linter must be unkeyed, got: {text}"
        );
    }

    // --- Golden Path B: retrieval augmentation / applicable_linters (ISI-7813)

    /// A decision fact keyed on a project, so an op-1 fetch returns a non-linter
    /// fact whose `entity.project` the resolver narrows context linters on.
    fn decision_envelope(subject: &str, project: &str) -> Value {
        serde_json::json!({
            "source": { "kind": "telemetry_learning", "emitted_at": "2026-11-25T10:00:00Z" },
            "entity": { "project": project },
            "fact": { "type": "decision", "subject": subject, "body": "chose postgres" }
        })
    }

    /// Golden Path B: `memory_fetch` returns facts PLUS an additive
    /// `applicable_linters` block — the union of the global (tenant-floor)
    /// linter and the context linter for the returned fact's project, ordered
    /// global-first. A caller gets the golden path alongside the recall in one
    /// round-trip.
    #[tokio::test]
    async fn fetch_folds_in_applicable_linters() {
        let svc = service();
        let v = &*verifier("tenant-lint", i64::MAX);

        // Seed: a global linter, a context linter on proj-alpha, and a plain
        // decision fact on proj-alpha (the recall the resolver keys off).
        for line in [
            store_line(&linter_envelope("no-unsafe-eval", None), 1),
            store_line(&linter_envelope("no-console-log", Some("proj-alpha")), 2),
            store_line(&decision_envelope("db-choice", "proj-alpha"), 3),
        ] {
            let r = handle_line(&svc, v, &admission(), &line)
                .await
                .expect("reply");
            assert!(
                r.result.unwrap().get("isError").is_none(),
                "seed store failed"
            );
        }

        // Fetch the decision — not the linters themselves — so the fold-in runs.
        let fetch = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.project":"proj-alpha","type":"decision"}}}"#;
        let resp = handle_line(&svc, v, &admission(), fetch)
            .await
            .expect("reply");
        let result = resp.result.expect("ok reply");
        assert!(result.get("isError").is_none(), "fetch: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();

        // Facts carry the decision, not a linter (linters are not recall).
        assert_eq!(payload["facts"][0]["fact_type"], "decision", "got: {text}");
        // The additive block resolves both scopes, global first.
        let linters = payload["applicable_linters"]
            .as_array()
            .expect("applicable_linters present");
        assert_eq!(linters.len(), 2, "global + context, got: {text}");
        assert_eq!(linters[0]["scope"], "global");
        assert_eq!(linters[0]["fact.subject"], "no-unsafe-eval");
        assert_eq!(linters[1]["scope"], "context");
        assert_eq!(linters[1]["fact.subject"], "no-console-log");
        // The rule body round-trips structured (severity is lifted for order).
        assert_eq!(linters[0]["severity"], "warn");
        assert_eq!(linters[1]["fact.body"]["match"]["kind"], "regex");
    }

    /// The fold-in is default-on but honors the opt-out flag: a caller passing
    /// `applicable_linters: false` gets facts only — backward-compatible for
    /// callers that never want the block.
    #[tokio::test]
    async fn fetch_opt_out_omits_applicable_linters() {
        let svc = service();
        let v = &*verifier("tenant-lint", i64::MAX);
        for line in [
            store_line(&linter_envelope("no-unsafe-eval", None), 1),
            store_line(&decision_envelope("db-choice", "proj-alpha"), 2),
        ] {
            handle_line(&svc, v, &admission(), &line)
                .await
                .expect("reply");
        }

        let fetch = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_fetch","arguments":{"entity.project":"proj-alpha","type":"decision","applicable_linters":false}}}"#;
        let resp = handle_line(&svc, v, &admission(), fetch)
            .await
            .expect("reply");
        let text = resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert!(
            payload.get("applicable_linters").is_none(),
            "opt-out must omit the block, got: {text}"
        );
        assert!(
            payload.get("facts").is_some(),
            "facts still returned: {text}"
        );
    }

    /// `memory_search` folds in `applicable_linters` too, in the same round-trip.
    /// The global linter resolves even with an empty recall set (it is the
    /// tenant floor, not query-relevance-gated) — proving the resolver reads it
    /// deterministically, not from the semantic ranking path (ISI-7813).
    #[tokio::test]
    async fn search_folds_in_global_applicable_linters() {
        let svc = service_semantic();
        let v = &*verifier("tenant-a", i64::MAX);

        let r = handle_line(
            &svc,
            v,
            &admission(),
            &store_line(&linter_envelope("no-unsafe-eval", None), 1),
        )
        .await
        .expect("reply");
        assert!(r.result.unwrap().get("isError").is_none(), "store failed");

        let search = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"memory_search","arguments":{"query":"anything","k":5}}}"#;
        let resp = handle_line(&svc, v, &admission(), search)
            .await
            .expect("reply");
        let result = resp.result.expect("ok reply");
        assert!(result.get("isError").is_none(), "search: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).unwrap();
        let linters = payload["applicable_linters"]
            .as_array()
            .expect("applicable_linters present on search");
        assert_eq!(linters.len(), 1, "the global linter, got: {text}");
        assert_eq!(linters[0]["scope"], "global");
        assert_eq!(linters[0]["fact.subject"], "no-unsafe-eval");
    }
}
