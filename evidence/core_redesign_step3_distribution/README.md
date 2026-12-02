# Wiredata recorder redesign review package

Prepared 2026-12-01 for design approval. Scope: core redesign Step 3, the Listener recorder and its rule-triggered Begin boundary.

The proposed design preserves non-blocking acquisition and existing recording formats while making byte ownership, recovery confirmation, and asynchronous completion explicit. It replaces the reviewed draft as a proposed implementation contract; it does not change the authoritative specification or authorize implementation.

## Reading order

1. [Design](design.md): the short proposal, compatibility decisions, and defect mapping.
2. [Execution contract](contract.md): state ownership, accounting, transitions, and difficult traces.
3. [Acceptance cases](acceptance.md): cases both implementations must pass before comparison.
4. [Review analysis](analysis.md): what the original draft got right, its defects, and the tradeoffs in this proposal.
5. [Evidence](evidence.md): repository baseline and supporting source excerpts.

[Original draft](original_draft.md) is preserved verbatim for comparison. `review.html` presents the design, contract, tests, analysis, and evidence in one offline, printable document. The Markdown files remain the editable sources. `SHA256SUMS.txt` covers every other file in the package.

## Approval boundary

Approval would adopt the behavior decisions in the design and the shared acceptance contract. Implementation would then proceed in small reviewed changes, with authoritative spec and ADR updates in their owning crate. Document version changes still require explicit approval. Neither implementing the recorder nor publishing or sending this package is part of its preparation.

The report-counting guarantees distinguish events committed by the recorder from delivery through a bounded report channel. Flush confirmation means successful handoff to the operating system, not power-loss durability.

## Provenance

Repository baseline: `b6a46dc551009804466d4996b0a9e4c496b6456b`.

Input: `evidence/core_redesign_step3.md`, supplied as a draft dated 2026-12-01. Its LT and LR identifiers are retained as traceability labels, not claims that fixes have already shipped. Analysis and replacement proposal prepared by Codex for the workspace owner.
