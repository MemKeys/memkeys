# ADR-0006: The execution-memory seam — a swappable port over the 4-op surface

- **Status:** Proposed (pending board / Agent-Substrate alignment)
- **Date:** 2026-12-27
- **Owner:** Architect (Winston)
- **Workstream:** Agent Substrate × MemKeys — Paperclip issue ISI-8603 (keystone of ISI-8585)
- **Relates to:** [`docs/architecture.md`](../architecture.md) (§ the fact envelope, § key extraction, § storage model / keyset), [`docs/retrieval-contract.md`](../retrieval-contract.md) (the four operations), [ADR-0003](ADR-0003-task-state-resume-convention.md) (`task_state` resume convention — this ADR generalizes it), [ADR-0005](ADR-0005-label-node-graph-projection.md) (labels / node grain)
- **Deciders:** Architect (author), ProxOps (K8squad wiring, ISI-8604), Claude Code (substrate harness, ISI-8605), Testing Architect (ContentRemixer conformance, ISI-8606), Challenger (review)
- **Freezes:** the port interface, the keyset mapping, the `EntryKind` wire binding, and the `exec:` subject grammar. ISI-8604 / 8605 / 8606 build against this shape; it must land **before the ISI-8577 cutover flip** so the pinned runtime carries the frozen seam.

---

## Context

The Agent Substrate orchestrates heterogeneous agent harnesses — **K8squad** and
**ContentRemixer** are the first two — behind a small set of frozen *ports*. The
**Dispatcher port** (how the Substrate hands work to an actor) is already frozen and
deliberately narrow: actors and harnesses depend on its shape, not on who implements
it. What the Substrate does **not** yet have is a peer abstraction for the other half
of an actor's lifecycle: **reading and writing its own execution memory** — the
decisions, outcomes, observations and resume-state an actor accumulates as it runs, so
a relaunched or downstream actor can pick up where the last one left off.

Today each harness would reach for a memory backend directly. That couples every actor
to a concrete store, re-forks the problem per harness, and makes the benchmark GO
re-eval (ISI-8577/8579) a comparison of apples to oranges. We want **one thin seam**
that every harness calls the same way, with MemKeys as *one* implementation behind it.

Two hard-won invariants constrain the design:

1. **MemKeys exposes exactly four operations** — `store` / `fetch` / `search` /
   `traverse` (the retrieval contract; ISI-6326/6331 migrated 26 agents to it with no
   shim). A fifth or sixth tool is off the table. The seam must express execution
   memory **entirely in terms of the existing four ops.**
2. **The Dispatcher port is frozen.** We do not touch it. The execution-memory seam is
   a **sibling port**, added alongside, not a change to dispatch.

ADR-0003 already solved the narrowest slice of this: a relaunched agent restoring its
`task_state` as a `telemetry_learning`/`context` fact anchored on the relaunch-stable
`entity.service`. This ADR **generalizes ADR-0003 into a first-class port** the whole
Substrate programs against — the checkpoint case of ADR-0003 becomes one `EntryKind`
of the port, unchanged on the wire.

## Decision

Define an **execution-memory port** — a backend-neutral interface the Substrate's
actors and harnesses call — plus a **keyset** that maps Substrate run/actor identity
onto MemKeys' canonical entity keys, plus a fixed **wire binding** from each logical
entry kind to one of the four ops. MemKeys is one implementation of the port; the port
names no MemKeys type. **No new MemKeys tool; no Dispatcher change; zero server
changes** (every call is an existing op with a fixed envelope template).

### 1 — The port interface (frozen)

Language-neutral; the Go shape below is the normative sketch (K8squad is Go; ISI-8604).
A conforming implementation exposes exactly these verbs — no more.

```go
// ExecutionMemory is the Agent Substrate's execution-memory seam: a thin,
// swappable port that actors and harnesses use to persist and recall their
// OWN execution memory. It is a SIBLING of the Dispatcher port, never a
// change to it. MemKeys is one implementation; this interface names no
// MemKeys type, so a different backend can satisfy it unchanged.
type ExecutionMemory interface {
    // Record persists one execution-memory entry and returns a stable ref.
    // Idempotent on (scope, entry.Actor, entry.Topic, entry.EventTime).
    Record(ctx context.Context, scope Scope, e Entry) (EntryRef, error)

    // Resume returns the newest checkpoint an actor wrote within a scope,
    // or (nil, nil) if it has none. The FIRST call a relaunched actor makes.
    Resume(ctx context.Context, scope Scope, actor string) (*Checkpoint, error)

    // Recall returns keyed execution-memory entries, newest-first.
    // Deterministic: same query → same set. No ranking, no embeddings.
    Recall(ctx context.Context, q Query) ([]Entry, error)

    // Search is OPTIONAL semantic recall. Returns ErrUnsupported when the
    // backend has no semantic tier — never an empty success (so callers can
    // degrade deliberately). Always bounded by the caller's tenant.
    Search(ctx context.Context, scope Scope, text string, k int) ([]Hit, error)

    // Trace is OPTIONAL relationship walking (supersession chains, work-item
    // links, producer attribution). Returns ErrUnsupported if unimplemented.
    Trace(ctx context.Context, start NodeRef, spec TraceSpec) (Subgraph, error)
}
```

```go
// Scope IS the keyset: the Substrate identity under which memory is keyed.
type Scope struct {
    Session  string   // stable across suspend→relaunch; the RESUME anchor
    Run      string   // one dispatch; fresh every launch; empty for checkpoints
    WorkItem WorkItem // optional work binding; server-enriched when omitted
}
type WorkItem struct{ Project, Issue, PR string }

type Entry struct {
    Kind       EntryKind // checkpoint | progress | settle | exchange | learning
    Actor      string    // logical actor/role → subject discriminator (see §4)
    Topic      string    // optional supersession grain within an actor
    Body       any       // text OR structured payload (the only producer-only datum)
    EventTime  time.Time // optional; when it happened; defaults to now
    Confidence float64   // optional; SHOULD be set for Kind=learning
    Supersedes EntryRef  // optional; prior entry this versions
    Thread     string    // required only for Kind=exchange
}

type Checkpoint struct {
    Actor     string
    Body      json.RawMessage // the resume state the actor wrote
    EventTime time.Time
    Ref       EntryRef
}

type Query struct {          // at least one of Session / WorkItem must be set
    Scope Scope
    Kind  EntryKind          // optional filter
    Actor string             // optional filter (subject-prefix, port-side)
    Limit int
    AsOf  time.Time          // optional point-in-time replay
}
```

**Why only these verbs.** They are the four ops, narrowed to the actor's vocabulary:
`Record`→store, `Recall`/`Resume`→fetch, `Search`→search, `Trace`→traverse. `Resume`
is a convenience read (a newest-first keyed fetch) called out separately because it is
the one call every relaunched actor *must* make first, and freezing its contract is the
whole point of ADR-0003.

### 2 — The keyset (Substrate identity → canonical MemKeys keys)

How execution memory is keyed. This table is frozen.

| Substrate identity | MemKeys key | Stability | Role in the seam |
|---|---|---|---|
| **Session** — execution scope spanning the runs of one logical task | `entity.service` | **stable across suspend→relaunch** | the resume anchor; the one key `Resume` reads on |
| **Run** — one dispatch / invocation | `entity.run` | fresh id every launch | live-run anchor for `progress`/`settle`; **never** a resume key |
| **Actor** — the logical role (`planner`, `coder`, `reviewer`…) | `fact.subject` = `exec:<actor>[:<topic>]` | producer-controlled, stable | discriminator **and** supersession grain (§4) |
| **Producer principal** — the authenticated caller | `entity.agent` | **server-stamped** (custody) | audit filter only — **not** the actor discriminator |
| **Work item** | `entity.project` / `entity.issue` / `entity.pr` | asserted or enriched | work binding; read-back axis for run-bound entries |

**The load-bearing subtlety (carried from ADR-0003):** `entity.agent` is *always*
overwritten by the authenticated principal. When several actors share one MCP principal
(the common Substrate case) it cannot tell `planner` from `coder`. So the **logical
actor lives in `fact.subject`, never in `entity.agent`** — subject is producer-controlled
and never custody-overwritten. `entity.agent` remains available as an audit filter.

The Substrate **session id must be stable across the suspend→relaunch boundary** and
exposed to the memory client. If a harness cannot guarantee that, it mints and persists
a stable id out-of-band (e.g. in its actor spec) and passes it as `Scope.Session`. This
is the single assumption the conformance gate (ISI-8606) validates.

### 3 — `EntryKind` → wire binding (frozen)

Each logical entry kind maps to exactly one `(source.kind, fact.type, required anchor)`
over the existing envelope (architecture § per-source matrix). Nothing new is invented.

| `EntryKind` | `source.kind` | `fact.type` | required anchor | survives relaunch? | read back by |
|---|---|---|---|---|---|
| `checkpoint` | `telemetry_learning` | `context` | `entity.service` (+`project`) | ✅ **yes** | `Resume(session, actor)` |
| `learning` | `telemetry_learning` | `learning` | `entity.service` or `entity.project` | ✅ yes | session / work item |
| `progress` | `gateway_flush` | `context` | `entity.run` | ❌ run is ephemeral | work item / session |
| `settle` | `run_settle` | `outcome` | `entity.run` | ❌ | work item |
| `exchange` | `a2a_exchange` | `observation` (or `decision`) | `entity.thread` | ❌ (reachable via thread) | thread / work item |

Only `checkpoint` and `learning` ride a **relaunch-stable anchor** (`service`/`project`
are producer-controlled; `run`/`thread` are not), which is exactly why `Resume` reads
checkpoints and nothing else. `progress`/`settle`/`exchange` are the *history* of a run,
read back by work item — valuable for audit and for a *downstream* actor, but never the
thing a *relaunched* actor restores from.

### 4 — Subject grammar (frozen)

```
exec:<actor>[:<topic>]
```

- Reserved `exec:` namespace so execution-memory subjects never collide with other
  subject conventions (and are greppable as a set). The ADR-0003 `task_state:<role>`
  subject is the one legacy checkpoint spelling; new writers use
  `exec:<actor>:checkpoint`. Both resolve by the same mechanics — subject is just the
  supersession grain — so the two coexist with zero migration.
- `<actor>` — the logical role; matches `^[a-z][a-z0-9_-]{0,63}$`.
- `<topic>` — optional; the thing successive entries are versions *of*.
  - `checkpoint` entries use the fixed topic `checkpoint`, so every checkpoint an actor
    writes shares one subject. `Resume` recovers the right one by **newest-first
    ordering** (§5) — it reads the latest and never a stale one — with no reliance on
    supersession. A writer MAY additionally set `Supersedes` (→ `fact.supersedes`) to
    collapse the history to one live record; it is an optimization, not a correctness
    requirement.
  - `decision`/`learning` entries use a topic slug → same-topic entries are versions of
    one another (set `Supersedes` to chain them), different topics coexist. Append-only
    observations may omit `<topic>`.

### 5 — Resume protocol (the first call on relaunch)

`Resume(scope, actor)` is a single keyed fetch, newest-first, port-side-filtered by the
actor's checkpoint subject — **no new query semantics, no supersession reliance**:

```jsonc
// Port call: Resume({Session:"sess-42", ...}, "planner")
// Wire (memory_fetch):
{ "entity.service": "sess-42", "type": "context", "limit": 16 }
// → fetch returns context facts newest-first (ORDER BY event_time DESC, id DESC);
//   the port returns the newest row whose fact.subject == "exec:planner:checkpoint"
//   (or the ADR-0003 "task_state:planner"), else (nil, nil).
```

Checkpoint write (`Record` with `Kind: checkpoint`):

```jsonc
// Wire (memory_store):
{ "envelope": {
    "source": { "kind": "telemetry_learning", "emitted_at": "<RFC3339>" },
    "entity": { "service": "sess-42", "project": "<work item>" },
    "fact":   { "type": "context", "subject": "exec:planner:checkpoint",
                "body": { /* resume state — producer-defined JSON */ } } } }
```

Run-bound progress (`Record` with `Kind: progress`) anchors on the ephemeral run and is
enriched to the work item — read back by `entity.issue`, not by the dead run id:

```jsonc
{ "envelope": {
    "source": { "kind": "gateway_flush", "emitted_at": "<RFC3339>" },
    "entity": { "run": "<dispatch id>" },
    "fact":   { "type": "context", "subject": "exec:planner:progress",
                "body": "scanned 40 files; 3 candidates" } } }
```

### 6 — Swappability (what a non-MemKeys backend must satisfy)

MemKeys is one implementation. Any backend behind this port must provide, **and only**:

1. **Keyed write** carrying the keyset dimensions (session, run, actor-as-subject,
   work item), with a stable entry ref and idempotency on re-write.
2. **Deterministic keyed read, newest-first** per `(scope, subject, kind)` — this is
   what makes `Resume` correct (the port takes the first matching-subject row).
   Supersession-collapse is a bonus when the backend offers it, not a requirement.
3. **Tenant isolation** derived from the verified principal, never the client.
4. **Semantic search that fails closed** (`ErrUnsupported`, never an empty success) when
   absent.
5. **Graph traversal** optional; `ErrUnsupported` if absent.

Everything else (bitemporal replay, digest tier, label nodes) is a MemKeys *bonus* the
port exposes when present but never *requires* — so the seam stays genuinely swappable.

## Scope / ownership

| # | Work | Owner | Issue | Lives in |
|---|------|-------|-------|----------|
| 1 | Port interface + keyset + wire binding (this ADR) + contract/arch docs + freeze guard | Architect | **ISI-8603** | this repo |
| 2 | K8squad harness: implement the port over MemKeys 4-op; wire `Resume` first | ProxOps | ISI-8604 | K8squad repo |
| 3 | Substrate harness integration: call the port from the actor lifecycle | Claude Code | ISI-8605 | substrate repo |
| 4 | ContentRemixer conformance: prove the same port shape round-trips | Testing Architect | ISI-8606 | CR repo |
| 5 | Deploy + benchmark GO re-eval on the frozen seam | ProxOps | ISI-8607 | feeds ISI-8577/8579 |

Items 2–5 are the live continuation path; they depend on this frozen shape and are
already filed as children of ISI-8585 with blocker edges on ISI-8603.

## Consequences

- **Positive:** one seam, every harness programs against it identically; MemKeys stays
  one swappable backend (benchmark GO re-eval is now like-for-like); the 4-op contract
  and the Dispatcher port are both untouched; ADR-0003 is subsumed, not broken;
  bitemporal replay (`AsOf`) and label nodes come free when the backend is MemKeys.
- **Negative / risk:** the seam is only as good as the harness wiring — an actor that
  skips `Resume` on relaunch resumes from nothing, exactly as in ADR-0003. The
  conformance gate (ISI-8606) and the GO re-eval (ISI-8607) are what prove the wiring;
  this ADR proves only the shape.
- **The one assumption to validate:** session-id stability across suspend→relaunch
  (§2). If a harness can't guarantee it, it mints a stable id out-of-band.
- **Rejected — a dedicated `memory` tool pair on MemKeys:** re-forks the 4-op surface we
  unified, needs a server release + an agent re-sweep, and buys nothing the
  `telemetry_learning`/`context` + `entity.service` anchor does not already give us.
- **Rejected — key the actor on `entity.agent`:** the server overwrites it with the
  principal, so shared-principal crews lose per-actor discrimination (ADR-0003 §2).
  The actor belongs in `fact.subject`.

## Freeze guard

The checkpoint round-trip — the load-bearing correctness claim (`Resume` recovers the
newest checkpoint on the stable session anchor, not a stale one) — is guarded in-repo by
`crates/memkeys-server/src/mcp.rs`:

- `task_state_round_trips_and_newest_wins` (ADR-0003) — the `task_state:<role>` spelling.
- `exec_checkpoint_resume_recovers_newest` (this ADR) — the generalized `exec:<actor>:checkpoint`
  spelling on the `entity.service` session anchor, proving the frozen seam uses the same
  store/fetch mechanics with zero server change.
