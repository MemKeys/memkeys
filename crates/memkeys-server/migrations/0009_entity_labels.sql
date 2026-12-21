-- MemKeys c2 — generic client-assertable entity labels (parent plan: the
-- generic-labels design; see docs/architecture.md and docs/retrieval-contract.md).
--
-- A label is an arbitrary, client-asserted `(key, value)` pair carried in the
-- envelope's `entity.labels{}` map and persisted as a durable, queryable filter
-- dimension — the generalization of the fixed first-class entity keys
-- (entity.project/issue/pr/... of 0001) to a namespace the client owns. Unlike
-- `entity.agent` (custody-stamped from the authenticated principal, §4),
-- labels are NEVER server-overwritten: the server validates shape only
-- (charset/length/count/no-collision, enforced in pipeline.rs) and stores them
-- verbatim.
--
-- Storage decision (plan "Open decision"): a single JSONB column, not a
-- normalized `fact_labels` side table. Labels are a low-cardinality,
-- per-fact set read back whole with the record (op-1 fetch / op-4 hydration);
-- a JSONB column keeps them co-located with the SoT row (one write, one read,
-- no join) and the `@>` containment predicate is exactly the ANDed-equality
-- filter the retrieval contract specifies. Existing rows default to `{}` — no
-- backfill.

-- A GIN index over a composite of a scalar (tenant_id TEXT) and a jsonb column
-- needs the btree_gin extension so the scalar can participate in the GIN key.
CREATE EXTENSION IF NOT EXISTS btree_gin;

ALTER TABLE facts ADD COLUMN entity_labels jsonb NOT NULL DEFAULT '{}'::jsonb;

-- Composite GIN index so the WS-4 Invariant-T tenant floor stays index-covered
-- together with the `entity_labels @> '{"k":"v", ...}'` containment predicate
-- that op-1 fetch and op-4 search scope use for label filtering. `jsonb_path_ops`
-- is the smaller, faster operator class for `@>`-only workloads (we never probe
-- key existence alone), and keeping `tenant_id` as the leading GIN key means a
-- label probe never scans across tenants.
CREATE INDEX facts_tenant_labels_gin
    ON facts USING gin (tenant_id, entity_labels jsonb_path_ops);
