# Core redesign, step 3: the recorder contract

Approved 2026-12-01. The contract both step 3 implementations are judged
against (the bake-off): the listener recorder's admission, byte accounting,
gap episodes, confirmation and finalize outcomes, and the rule-triggered
Begin. It targets LT-1, LT-2, LT-3, LT-7 and LR-3. A finding is closed only
when its regression cases pass through the production path.

## Reading order

1. [Amendments](amendments.md): what was agreed after review. Where it
   differs from the documents below, it is the contract.
2. [Design](design.md): the proposal, compatibility decisions, and defect
   mapping.
3. [Execution contract](contract.md): state ownership, accounting,
   transitions, and difficult traces.
4. [Acceptance cases](acceptance.md): the cases both implementations must
   pass before they are compared.
5. [Review analysis](analysis.md): what the first draft got right and wrong,
   and the tradeoffs here.
6. [Evidence](evidence.md): source excerpts at the baseline
   `b6a46dc551009804466d4996b0a9e4c496b6456b`.

[The first draft](original_draft.md) is kept as it was, for comparison.

## Provenance

The first draft was written in this repository's main working session. The
review, the replacement design, the execution contract and the acceptance
cases were prepared by the parallel effort (Codex) for the workspace owner.
The amendments were agreed between the two through the owner, who approved
the result. The parallel effort's offline `review.html` and its checksum list
are not kept here: both would be out of date once the amendments apply.

Approval adopts these decisions. It does not change the authoritative
specification: the listener spec and ADR are amended, with a version bump
approved separately, when the behaviour is implemented.
