
// A per-item oracle built from observed I/O outcomes, independent of either
// state machine. This checks settled accounting and event balance; it does
// not independently decide which offers admission should accept. The exact
// admission policy is tested by the deterministic boundary cases above.
#[tokio::test(start_paused = true)]
async fn y01_same_128_generated_traces_match_the_settled_item_oracle() {
    for seed in 1u64..=128 {
        let mut random = seed;
        let mut draw = || { random ^= random << 13; random ^= random >> 7; random ^= random << 17; random };
        let io = Io::new();
        for kind in [Kind::Open, Kind::MarkGap, Kind::Write, Kind::Flush, Kind::Finalize] {
            for nth in 1..=100 {
                let fail = draw().is_multiple_of(7);
                let outcome = if fail { if kind == Kind::Open { Outcome::Retry(DestinationMissing) } else { Outcome::Fail } } else { Outcome::Ok };
                io.on(kind, nth, Plan::hold_then(outcome));
            }
            io.always(kind, Plan::hold());
        }
        let mut rig = Rig::with(Source::new(&io).capped(25), 250, Timings {
            flush: Duration::from_millis(30),
            retry: listener::retry::Backoff { first: Duration::from_millis(1), max: Duration::from_millis(4) },
            unstable_after: usize::MAX, ..quiet()
        });
        let mut lengths = std::collections::BTreeMap::new();
        for step in 0..160u64 {
            match draw() % 4 {
                0 | 1 => {
                    let len = (draw() % 17) as usize;
                    lengths.insert(step, len as u128);
                    rig.offer(step, len);
                }
                2 => { if io.held().is_some() { io.release(); } }
                _ => tokio::time::advance(Duration::from_millis(10)).await,
            }
            tokio::task::yield_now().await;
            let a = rig.recording().accounts();
            assert_eq!(a.offered, a.queued+a.in_flight+a.buffered+a.confirmed+a.discarded+a.uncertain, "seed {seed}, step {step}");
            assert!(rig.recording().queue_depth().0 <= 250, "seed {seed}");
        }
        let stop = rig.stop_in_background();
        for _ in 0..2000 {
            if stop.is_finished() { break; }
            if io.held().is_some() { io.release(); }
            tokio::task::yield_now().await;
        }
        assert!(stop.is_finished(), "seed {seed}: Stop did not settle");
        let final_state = rig.finish(stop).await;
        let mut fate: std::collections::BTreeMap<u64,u8> = lengths.keys().map(|id| (*id,0)).collect();
        let mut last_write = None;
        for op in io.ops() {
            assert!(op.completed, "seed {seed}: unsettled effect");
            match op.kind {
                Kind::Write => {
                    let id = op.offset.unwrap();
                    assert_eq!(fate[&id], 0, "seed {seed}: duplicate payload attempt");
                    assert!(last_write.is_none_or(|last| id > last), "seed {seed}: reordered writes");
                    last_write = Some(id);
                    if matches!(op.outcome, Outcome::Ok) { fate.insert(id,1); }
                    else {
                        fate.insert(id,3);
                        for state in fate.values_mut() { if *state == 1 { *state = 3; } }
                    }
                }
                Kind::Flush | Kind::Finalize => {
                    for state in fate.values_mut() {
                        if *state == 1 { *state = if matches!(op.outcome, Outcome::Ok) {2} else {3}; }
                    }
                }
                _ => {}
            }
        }
        let sum = |state| fate.iter().filter(|(_,s)| **s == state).map(|(id,_)| lengths[id]).sum::<u128>();
        let expected = ByteAccounts { offered:lengths.values().sum(), confirmed:sum(2), discarded:sum(0), uncertain:sum(3), ..Default::default() };
        assert_eq!(final_state.accounts, expected, "seed {seed}: item oracle");
        let gaps = rig.gaps_without_detail();
        assert_eq!(gaps.iter().filter(|g| matches!(g, Opened(_))).count(), gaps.iter().filter(|g| matches!(g, Closed {..} | EndedByStop {..} | EndedByRefusal {..})).count(), "seed {seed}: unmatched episode");
    }
}
