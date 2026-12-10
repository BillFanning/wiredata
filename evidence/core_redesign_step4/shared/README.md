# Shared Step 4 acceptance cases

These files exercise public production APIs in A and C. Copy `stop_observers.rs` to `listener/tests/step4_stop_observers.rs` and `open_results.rs` to `listener/tests/step4_open_results.rs` in the candidate worktree, then run:

```powershell
cargo test -p listener --test step4_stop_observers --test step4_open_results
```

The cases cover discarded Stop observers, discarded completed results, Stop admission outside a runtime, accepted configuration retained across an open result, and resource exclusion until a held result is disposed of. They also require a later successful run to preserve an earlier incomplete Stop in the shutdown outcome.

The expected distinction is between losing an observer and losing work: an observer may disappear while the admitted drain succeeds, in which case its recorded outcome is complete. Actual timeout or failed finalization remains incomplete. Stop admission without an execution context must refuse before changing the channel, rather than panic after moving its handle.

No candidate-specific adapter is needed for these cases. Do not weaken the assertions to accommodate a candidate. This is an initial shared suite, not the full acceptance contract: physical blocking-worker retention, command admission/result capacity, the independent reference model, and GUI/CLI equivalence still require coverage.
