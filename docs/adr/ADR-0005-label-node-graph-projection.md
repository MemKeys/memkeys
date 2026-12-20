# ADR-0005: Graph projection & traversal of generic label nodes

- **Status:** Proposed (implementation blocked on ISI-8462 / S1 `entity.labels{}` landing on `main`)
- **Date:** 2026-12-20
- **Owner:** Architect (Winston)
- **Workstream:** Generic labels (c2) — Paperclip issue ISI-8467 (traversal follow-up of ISI-8462 / plan ISI-8460)
- **Relates to:** [`docs/architecture.md`](../architecture.md) §5.4.1 (graph projection), §10 (edge-row schema); ADR-GRAPH (WS-2/ISI-5867, rev 4 — node-id scheme, edge vocabulary, bounds, H3 replay-stability); [`docs/retrieval-contract.md`](../retrieval-contract.md) (label filter dimension); migration `0002_graph_projection.sql`, `0009_entity_labels.sql`

---

## Context

S1 (ISI-8462) shipped the server for generic client-asserted `entity.labels{}`:
a per-fact `BTreeMap<String, String>` validated for shape only (charset
`^[a-z][a-z0-9_]{0,31}$`, value ≤256, ≤16 pairs/fact, no collision with a
fixed entity key) and stored verbatim in a `entity_labels jsonb` column
(migration `0009`). Labels are a **Fetch/Search filter dimension** (`@>`
containment); they are an open-ended, **client-owned keyspace** — the server is
not the authority on a label's value (unlike `entity.agent`, which is
custody-stamped).

**Graph traversal of label nodes was deliberately deferred to this issue.** The
reason is a type-system / invariant tension, not a storage one:

- `graph::NodeKind` is a fixed **`Copy`** enum (`fact`,
  `entity.project/issue/pr/agent/run`, `a2a_hint`) with a 1:1 enum↔wire-string
  mapping (`as_str` / `parse`) that the node-id encoding `"{tenant}|{kind}|{local}"`
  depends on for **injectivity**. A `labels.<k>` node kind is a *dynamic* kind
  segment (the key `k` is client-owned), so it cannot be a static enum variant
  without carrying `k` — which makes `NodeKind` non-`Copy`.
- The graph projection has an **H3 replay-stability** invariant: the derived
  edge set must be a pure, deterministic function of the committed facts so a
  `Rebuild` converges. ADR-GRAPH deliberately limited the entity node kinds
  (even `thread`/`service` get *no* graph node). Projecting an open label
  keyspace is a real expansion of what the graph materializes and warrants an
  explicit decision — this ADR.
- **No consumer needed it at S1 time:** deploy verification (S3) and the
  contentremixer client (S4/S5) use labels only as a Fetch/Search filter. None
  traverse labels.

What this ADR establishes: *how* label nodes enter the graph, so the
implementation (gated on S1) is mechanical and reviewed-ahead.

## Blast-radius finding (why the "costly" option is actually cheap)

A measurement of the `graph` module before deciding:

- `NodeKind` is used at ~108 sites, but it is stored only in `Node.kind`,
  `NodeRef.kind`, and `EdgeRow.{src,dst}_kind` — **all three structs derive
  `Clone`, none derive `Copy`.** The `edges` table columns `src_kind`/`dst_kind`
  are free **`TEXT`** (migration `0002`), and the `edge_type` `CHECK` already
  admits `entity_fact` — **no migration is needed.**
- The only true `Copy`-dependence is a handful of by-value *reuse* sites inside
  `node_id`/`derive_edges` and three `kind.as_str()` call sites. Dropping `Copy`
  there is compiler-guided and mechanical (`&self` + a `Cow`, one `.clone()` at
  the reuse site).
- `require_node` (start-node ownership) parses the id, checks
  `tenant`-segment + `kind == node.kind`, then checks edge presence **by node-id
  string** — kind-agnostic. It works for a label start node *unchanged* once
  `parse` recognizes `labels.<k>`.

So the unified representation the deferral note flagged as expensive
(non-`Copy` enum with `Label { key }`) is in fact a ~small, compiler-verified
diff that keeps one source of truth for "what kind of node is this." The
alternative — a parallel string lane beside the enum — would fork `Node`,
`NodeRef`, `EdgeRow`, `parse_node_id`, and every kind match into two code paths
for one concept. Boring-and-simple favors the unified type.

## Decision

### 1. `NodeKind` gains one owned variant; it becomes `Clone`, not `Copy`

```rust
pub enum NodeKind {
    Fact,
    EntityProject, EntityIssue, EntityPr, EntityAgent, EntityRun,
    A2aHint,
    Label { key: String },   // the client-owned label key `k` of `labels.<k>`
}
```

- `as_str(&self) -> Cow<'static, str>`: the fixed arms return
  `Cow::Borrowed("fact" | "entity.project" | …)` exactly as today (the wire
  strings are unchanged — no existing node id churns); the `Label` arm returns
  `Cow::Owned(format!("labels.{key}"))`.
- `parse(s) -> Option<Self>`: if `s` strips the prefix `labels.` **and** the
  remainder matches the S1 label-key charset `^[a-z][a-z0-9_]{0,31}$`, return
  `Label { key }`; otherwise fall through to the fixed table. The charset guard
  is what keeps `parse` a total inverse of `as_str` (a kind segment is *either*
  a known fixed string *or* a validly-shaped `labels.<k>`, never both — no fixed
  kind starts with `labels.`).
- Keep `derive(PartialEq, Eq, Hash)` (they derive cleanly over `String`); **drop
  `derive(Copy)`**.

### 2. Wire form stays a flat string (custom serde, not the derive)

`NodeKind` currently serializes via `#[serde(rename_all = "snake_case")]`, which
would render `Label { key }` as a nested `{"label":{"key":…}}` — breaking the
flat-string wire contract the four-op surface uses for `start.kind`. Replace the
derive with `#[serde(into = "String", try_from = "String")]` backed by
`as_str()` / `parse()`. Fixed kinds keep their exact current wire strings
(`entity.project`, `a2a_hint`, …); a label start node is addressed as
`start.kind = "labels.<k>"`, `start.id = "{tenant}|labels.<k>|<v>"`. A malformed
kind string is a deserialize error → surfaced as the usual `not_found`, never a
leak.

### 3. Node-id encoding is unchanged; injectivity preserved

The triple is still `"{tenant}|{kind}|{local}"` with each segment
percent-encoded for `|` and `%`. For a label node: `kind = labels.<k>`,
`local = <v>`. Injectivity holds because (a) the three-segment structure is
unchanged, (b) the validated key charset excludes `|`, `%`, and any second `.`,
so `labels.price` and `labels.price_tier` never alias, and (c) a label kind
segment can never collide with a fixed kind. Add a thin
`label_node_id(tenant, key, value)` helper = `node_id(tenant, &NodeKind::Label{key}, value)`;
`parse_node_id` needs no new branch — it already returns whatever `NodeKind::parse`
yields.

### 4. `derive_edges` projects one `entity_fact` edge per label pair

After the fixed-dimension loop, iterate the fact's `entity.labels` (a
`BTreeMap`, so iteration order is deterministic — H3):

```
for (k, v) in &fact.entity.labels {
    EdgeRow {
        src_kind: NodeKind::Label { key: k.clone() },   // label node
        src_id:   label_node_id(tenant, k, v),
        dst_kind: NodeKind::Fact,
        dst_id:   fact_node_id(tenant, fact.id),
        edge_type: EdgeType::EntityFact,                 // reuse — no new type
        project:  fact.entity.project.clone(),           // MED-10: project rides every edge
        event_time: fact.event_time,
    }
}
```

The edge direction (**label node → fact**) matches every other `entity_fact`
edge (entity → fact). Labels anchor **only** `entity_fact` — no `produced_by`,
no `supersedes` — exactly like a fixed entity dimension. The DB write path
(`src_kind.as_str()` → `TEXT`) and the `Project`/`Rebuild` convergence are
untouched; because the rule is a pure function of the validated label map, a
replay reproduces byte-identical edges (H3).

### 5. Traverse returns label nodes with zero engine change

- `require_node` accepts a `labels.<k>` start unchanged (§ blast-radius): it
  enforces `kind == node.kind` (so the client's declared kind must agree with
  the key embedded in the id — a consistency check, fail-closed on mismatch)
  and checks presence by node-id string.
- `run_bfs` derives `Node.kind` via `parse_node_id`, which now yields
  `Label { k }` for a label node id — so traversal *returns* label nodes, and a
  fact's `In`-edges include its labels. No change to the bounded BFS, the
  fanout/budget/deadline bounds, or the cursor.
- **Fanout note:** a popular label (`labels.env=prod`) can have very high
  fan-out. This is already covered by the existing per-level `fanout_cap` and
  `node_budget` DoS bounds with the `fanout` / `node_budget` truncation reasons —
  no new bound is introduced, and none is needed.

### 6. Docs

Promote `docs/architecture.md` §5.4.1 and `docs/retrieval-contract.md` from
"labels are a filter dimension, graph traversal is a planned extension" to the
implemented contract: a label node id `"{tenant}|labels.<k>|<v>"`, traversable
as an `entity_fact` source, bounded like any other node.

## Consequences

**Positive**
- One unified `NodeKind` — no forked string lane; every kind match stays total.
- No migration, no new `edge_type`, no new MCP tool, no new op (stays inside the
  four-op surface).
- Replay-stable by construction (pure function of the validated `BTreeMap`).
- Injectivity and the fail-closed `not_found` discipline are preserved verbatim.

**Negative / accepted**
- `NodeKind` loses `Copy`. Mitigation: mechanical, compiler-verified; fixed-kind
  `as_str` still borrows `&'static`.
- `as_str` allocates for the label arm (a `format!` per label edge derived).
  Accepted: edge derivation is a write-path, not a hot read loop, and the
  allocation is bounded by ≤16 labels/fact.
- The graph now materializes an open, client-owned keyspace. Accepted and
  bounded by the S1 validation (charset/length/count) and the existing traverse
  bounds; labels carry no body text (topology only), same as every node.

## Alternatives considered

- **Keep `NodeKind` `Copy`; carry the label key in a parallel `String` lane
  beside the enum** (`EdgeRow.src_kind: String`, `Node.kind` gains a string
  escape hatch). Rejected: forks one concept into two representations across
  `Node`/`NodeRef`/`EdgeRow`/`parse_node_id` and every kind match — more code,
  two code paths, easy to drift. The `Copy` it preserves buys nothing the
  structs need (they are `Clone` already).
- **A fixed-size inline Copy key (`[u8; 32]`)** to keep `Copy`. Rejected:
  grotesque, and still needs custom serde and length handling — all cost, no
  clarity.
- **A dedicated non-`entity_fact` edge type for labels.** Rejected: a label→fact
  relationship *is* the entity-fact relationship (an entity node anchoring a
  fact); a new type would need a migration (the `edge_type` `CHECK`) and split
  every `entity_fact` consumer for no semantic gain.

## Implementation gate

Implementation is **blocked on ISI-8462 (S1) merging to `main`**: `derive_edges`
reads `fact.entity.labels`, which does not exist on `main` until S1 lands. This
ADR is the reviewed-ahead decision; once S1 merges, the implementation is the
mechanical diff described in §1–§6 plus unit tests (label-node round-trip,
injectivity vs. fixed kinds, one-`entity_fact`-edge-per-pair in `derive_edges`,
a label-start traverse integration test) and the doc promotion of §6.
