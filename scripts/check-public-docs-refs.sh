#!/usr/bin/env bash
# check-public-docs-refs.sh — fail if any published doc carries an internal
# reference that must never reach the public website.
#
# Why this lives here: the public site (MemKeys/memkeys-website) publishes a
# curated allowlist of docs from this repo's docs/ tree and runs a build-time
# guard (scripts/sync-docs.mjs → assertClean) that rejects internal ticket ids
# (ISI-<digits>) and the internal tooling name ("paperclip"). That guard only
# fires in the website's *nightly* Deploy, so a leak sits red for a full cycle
# before anyone notices (ISI-8045). This pre-merge check runs the same patterns
# over the same allowlist in the *authoring* PR, so the leak fails here first.
#
# Keep PUBLIC_DOCS in sync with the website allowlist:
#   MemKeys/memkeys-website:scripts/sync-docs.mjs  (const PUBLIC_DOCS)
#
# Usage: scripts/check-public-docs-refs.sh
# Exit:  0 = clean, 1 = violation(s) found, 2 = an allowlisted doc is missing.

set -euo pipefail

# The public documentation set — the ONLY repo docs published to the site.
# Mirror of PUBLIC_DOCS in MemKeys/memkeys-website:scripts/sync-docs.mjs.
PUBLIC_DOCS=(
  "docs/what-is-memkeys.md"
  "docs/architecture.md"
  "docs/connect-your-agents.md"
  "docs/agent-mcp-transport.md"
  "docs/k8s-operator.md"
  "docs/retrieval-contract.md"
  "docs/configuration.md"
)

# Internal references that must never reach the published site. Case-insensitive,
# matching the website guard's FORBIDDEN patterns (/isi-\d+/i, /paperclip/i).
FORBIDDEN_RE='isi-[0-9]+|paperclip'

# Resolve paths relative to the repo root so the check works from any cwd.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

missing=0
violations=0

for doc in "${PUBLIC_DOCS[@]}"; do
  if [ ! -f "$doc" ]; then
    echo "::error file=$doc::published doc is in the allowlist but missing from the repo — update scripts/check-public-docs-refs.sh (and the website allowlist) if it was renamed or removed."
    missing=1
    continue
  fi
  # grep -n for line numbers, -i case-insensitive, -E extended regex. Each hit
  # is emitted as a GitHub Actions error annotation pointing at the file:line.
  while IFS=: read -r lineno line; do
    [ -z "$lineno" ] && continue
    echo "::error file=$doc,line=$lineno::internal reference in published doc: ${line# }"
    echo "  $doc:$lineno: ${line# }"
    violations=$((violations + 1))
  done < <(grep -niE "$FORBIDDEN_RE" "$doc" || true)
done

if [ "$violations" -gt 0 ]; then
  echo ""
  echo "FAILED: $violations internal reference(s) found in the published-doc allowlist."
  echo "Internal ticket ids (ISI-<digits>) and the tooling name \"paperclip\" must"
  echo "never reach the public site. Remove them from the source doc under docs/."
  echo "Public lineage text (ADR-xxxx, \"Golden Path B/C\", external credits) is fine."
  exit 1
fi

if [ "$missing" -ne 0 ]; then
  exit 2
fi

echo "check-public-docs-refs: clean — ${#PUBLIC_DOCS[@]} published doc(s) scanned, zero internal references."
