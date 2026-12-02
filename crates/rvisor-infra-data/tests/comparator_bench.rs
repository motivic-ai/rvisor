#![forbid(unsafe_code)]

//! Unit tests for the trial-order functions in `benches/comparator.rs`.

#[allow(dead_code)]
#[path = "../benches/comparator.rs"]
mod comparator;

use comparator::{bench_5_order, nth_order};

#[test]
fn bench_order_balances_first_place_over_3_trials_and_every_order_over_6() {
    for start in 0..12 {
        let mut firsts: Vec<usize> = (start..start + 3).map(|k| nth_order(3, k)[0]).collect();
        firsts.sort_unstable();
        assert_eq!(firsts, [0, 1, 2], "trials {start}..{}", start + 3);
        let mut orders: Vec<Vec<usize>> = (start..start + 6).map(|k| nth_order(3, k)).collect();
        orders.sort();
        orders.dedup();
        assert_eq!(orders.len(), 6, "trials {start}..{}", start + 6);
    }
}

#[test]
fn bench_5_order_for_7_servers_varies_first_place_and_adjacency_over_6_trials() {
    for row in 0..20 {
        let orders: Vec<Vec<usize>> = (0..6).map(|k| bench_5_order(7, k, row)).collect();
        for o in &orders {
            let mut sorted = o.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..7).collect::<Vec<_>>(), "row {row}: {o:?}");
        }
        let mut firsts: Vec<usize> = orders.iter().map(|o| o[0]).collect();
        firsts.sort_unstable();
        firsts.dedup();
        assert_eq!(firsts.len(), 6, "row {row}: a server ran first twice");
        let mut pairs: Vec<(usize, usize)> = orders
            .iter()
            .flat_map(|o| o.windows(2).map(|w| (w[0], w[1])))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        assert_eq!(pairs.len(), 6 * 6, "row {row}: an adjacency repeated");
    }
}

#[test]
fn bench_5_order_uses_only_full_cycles_when_strides_share_a_factor() {
    for n in [1, 2, 4, 5, 6, 8, 9] {
        for k in 0..12 {
            let mut o = bench_5_order(n, k, k / 3);
            o.sort_unstable();
            assert_eq!(o, (0..n).collect::<Vec<_>>(), "n {n} trial {k}");
        }
    }
}
