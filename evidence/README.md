# Review evidence

Summary of the core redesign's review record, 2026-11-29 to 2026-12-08. The full
record was removed from the working tree on 2026-12-23. Git keeps it at commit
`0203700`:

```text
git show 0203700:evidence/core_redesign_evidence.txt
git ls-tree -r --name-only 0203700 evidence
```

## Why the core was redesigned

A review of 448 commits reconstructed 245 past product defects, 113 of them
linked to reviews. Three causes accounted for 69% of the linked ones:
concurrency and ordering (33), distributed state and lifecycle (24), and errors,
cleanup and finalization (21). The conclusion was a structural weakness in
coordinating state, ownership and completion, repairable without a rewrite.

Ids such as EH24, MH60, LR46 and LO13 in ADRs and comments are rows of that
ledger, `core_redesign_evidence.txt`. `core_redesign_dispositions.md` says which
of them had a test by 2026-11-30.

## What was compared

| Step | Compared | Outcome |
|---|---|---|
| 3, recorder | Two implementations, `07d5fa2` and `f70df17`, against one contract and shared cases | The report recommended `07d5fa2`; it passed all 79 shared checks and the other failed 8, from seven causes. Record: `step3_comparison_codex/report.md`. |
| 4, channel lifecycle | Three entries, one withdrawn; the other two were then developed together | Listener ADR-094 to ADR-099. Record: `core_redesign_step4/`. |

The decisions that came out of the redesign are in the ADRs, which are
authoritative. Nothing here is.
