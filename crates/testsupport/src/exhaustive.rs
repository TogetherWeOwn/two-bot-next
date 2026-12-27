//! Helpers for tests that try every case up to a bound.

use std::fmt::Debug;

/// Run every sequence of 1 to `depth` operations, each from a fresh `start`.
///
/// `step` applies one operation to the real code and says which rule broke. Short sequences run
/// first, so the panic names a shortest one.
#[track_caller]
pub fn every_sequence<S, Op: Copy + Debug>(
    depth: usize,
    ops: &[Op],
    start: impl Fn() -> S,
    step: impl Fn(&mut S, Op) -> Result<(), String>,
) {
    for picks in (1..=depth).flat_map(|length| tuples(length, ops.len())) {
        let mut state = start();
        for (at, &pick) in picks.iter().enumerate() {
            if let Err(broken) = step(&mut state, ops[pick]) {
                let trace: Vec<Op> = picks[..=at].iter().map(|&pick| ops[pick]).collect();
                panic!("{broken}\n  shortest trace: {trace:?}");
            }
        }
    }
}

/// Every list of `length` numbers below `base`.
pub fn tuples(length: usize, base: usize) -> impl Iterator<Item = Vec<usize>> {
    let first = (base > 0 || length == 0).then(|| vec![0; length]);
    std::iter::successors(first, move |picks| {
        let mut next = picks.clone();
        for pick in next.iter_mut().rev() {
            *pick += 1;
            if *pick < base {
                return Some(next);
            }
            *pick = 0;
        }
        None
    })
}

/// Every order of the numbers below `count`.
pub fn orders(count: usize) -> impl Iterator<Item = Vec<usize>> {
    tuples(count, count).filter(move |order| (0..count).all(|at| order.contains(&at)))
}

pub fn ensure(ok: bool, broken: impl FnOnce() -> String) -> Result<(), String> {
    ok.then_some(()).ok_or_else(broken)
}
