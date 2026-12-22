//! Helpers for the checks. Nothing here copies bot logic.

use std::fmt::Debug;

/// Run every sequence of 1 to `depth` operations, shortest first, each from a fresh `start`.
///
/// `step` applies one operation to real code and says what broke. The first failure is therefore a
/// shortest one. Returns how many sequences ran.
pub fn every_sequence<S, Op: Copy + Debug>(
    depth: usize,
    ops: &[Op],
    start: impl Fn() -> S,
    step: impl Fn(&mut S, Op) -> Result<(), String>,
) -> Result<u64, String> {
    let mut ran = 0;
    for length in 1..=depth {
        let mut picks = vec![0; length];
        loop {
            let mut state = start();
            for (at, &pick) in picks.iter().enumerate() {
                if let Err(broken) = step(&mut state, ops[pick]) {
                    let trace: Vec<Op> = picks[..=at].iter().map(|&pick| ops[pick]).collect();
                    return Err(format!("{broken}\n  shortest trace: {trace:?}"));
                }
            }
            ran += 1;
            if !next(&mut picks, ops.len()) {
                break;
            }
        }
    }
    Ok(ran)
}

/// Every tuple of `length` values below `base`.
pub fn tuples(length: usize, base: usize) -> impl Iterator<Item = Vec<usize>> {
    let mut picks = vec![0; length];
    let mut more = base > 0 || length == 0;
    std::iter::from_fn(move || {
        if !more {
            return None;
        }
        let found = picks.clone();
        more = next(&mut picks, base);
        Some(found)
    })
}

fn next(picks: &mut [usize], base: usize) -> bool {
    for pick in picks.iter_mut().rev() {
        *pick += 1;
        if *pick < base {
            return true;
        }
        *pick = 0;
    }
    false
}

/// Every order of `0..n`.
pub fn orders(n: usize) -> impl Iterator<Item = Vec<usize>> {
    tuples(n, n.max(1)).filter(move |order| {
        let mut seen = vec![false; n];
        order
            .iter()
            .all(|&at| !std::mem::replace(&mut seen[at], true))
    })
}

/// Print how much one check covered. `run.sh` copies these lines into the evidence.
pub fn covered(check: &str, cases: u64) {
    println!("COVERED\t{check}\t{cases}");
}

pub fn ensure(ok: bool, broken: impl FnOnce() -> String) -> Result<(), String> {
    ok.then_some(()).ok_or_else(broken)
}
