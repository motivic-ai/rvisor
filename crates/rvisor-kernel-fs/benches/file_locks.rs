#![forbid(unsafe_code)]

//! Byte-range lock set representation for one file:
//!
//! - **vec:** `rvisor_kernel_fs::RangeLocks`, one entry per owner range sorted by start
//!   (Linux keeps a per-inode list the same way).
//! - **segments:** gVisor `fsimpl/lock` style, a `BTreeMap` of disjoint segments each
//!   carrying its holders, split and re-merged on every change.
//!
//! Workloads, each with `n` locks already on the file:
//! - `others`: `n` other owners hold one read byte each; a new owner write-locks and
//!   unlocks a free byte between them (database page locks).
//! - `own`: one owner holds `n` write bytes; it locks and unlocks the gap between two
//!   of them, so every op merges three ranges and splits them back.
//! - `getlk`: `F_GETLK`-style conflict probe of a random byte on the `others` set.
//!
//! Run with: `cargo bench -p rvisor-kernel-fs --bench file_locks`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

use rvisor_kernel_fs::{LockOwner, LockRange, MAX_LOCK_RECORDS, RangeLocks};

const TRIALS: usize = 5;
const OPS: usize = 200_000;

trait LockSet: Default {
    fn conflict(&self, range: LockRange, write: bool, owner: LockOwner) -> bool;
    fn set(&mut self, range: LockRange, kind: Option<bool>, owner: LockOwner);
}

impl LockSet for RangeLocks {
    fn conflict(&self, range: LockRange, write: bool, owner: LockOwner) -> bool {
        RangeLocks::conflict(self, range, write, owner).is_some()
    }

    fn set(&mut self, range: LockRange, kind: Option<bool>, owner: LockOwner) {
        RangeLocks::set(self, range, kind, owner, 1);
    }
}

#[derive(Clone, PartialEq)]
struct Seg {
    end: u64,
    writer: Option<LockOwner>,
    readers: Vec<LockOwner>,
}

#[derive(Default)]
struct Segments(BTreeMap<u64, Seg>);

impl Segments {
    fn split_at(&mut self, at: u64) {
        if let Some((_, seg)) = self.0.range_mut(..at).next_back()
            && seg.end > at
        {
            let right = seg.clone();
            seg.end = at;
            self.0.insert(at, right);
        }
    }

    fn merge_around(&mut self, from: u64, to: u64) {
        let lo = self.0.range(..from).next_back().map_or(from, |(s, _)| *s);
        let hi = self.0.range(to..).next().map_or(to, |(s, _)| *s);
        let keys: Vec<u64> = self.0.range(lo..=hi).map(|(s, _)| *s).collect();
        let Some(&first) = keys.first() else {
            return;
        };
        let mut head = first;
        for &k in &keys[1..] {
            let (h, n) = (&self.0[&head], &self.0[&k]);
            if h.end == k && h.writer == n.writer && h.readers == n.readers {
                let end = n.end;
                self.0.remove(&k);
                self.0.get_mut(&head).unwrap().end = end;
            } else {
                head = k;
            }
        }
    }
}

impl LockSet for Segments {
    fn conflict(&self, range: LockRange, write: bool, owner: LockOwner) -> bool {
        let first = self
            .0
            .range(..=range.start)
            .next_back()
            .filter(|(_, s)| s.end > range.start);
        first
            .into_iter()
            .chain(self.0.range(range.start + 1..range.end))
            .any(|(_, s)| {
                s.writer.is_some_and(|w| w != owner)
                    || (write && s.readers.iter().any(|&r| r != owner))
            })
    }

    fn set(&mut self, range: LockRange, kind: Option<bool>, owner: LockOwner) {
        self.split_at(range.start);
        self.split_at(range.end);
        let mut cursor = range.start;
        let starts: Vec<u64> = self
            .0
            .range(range.start..range.end)
            .map(|(s, _)| *s)
            .collect();
        for s in starts {
            if kind.is_some() && cursor < s {
                self.0.insert(cursor, hold(s, kind, owner));
            }
            let seg = self.0.get_mut(&s).unwrap();
            if seg.writer == Some(owner) {
                seg.writer = None;
            }
            seg.readers.retain(|&r| r != owner);
            match kind {
                Some(true) => seg.writer = Some(owner),
                Some(false) => seg.readers.push(owner),
                None => {}
            }
            seg.readers.sort_unstable_by_key(|&o| owner_key(o));
            cursor = seg.end;
            if seg.writer.is_none() && seg.readers.is_empty() {
                self.0.remove(&s);
            }
        }
        if kind.is_some() && cursor < range.end {
            self.0.insert(cursor, hold(range.end, kind, owner));
        }
        self.merge_around(range.start, range.end);
    }
}

fn owner_key(o: LockOwner) -> u64 {
    match o {
        LockOwner::Posix(id) => id,
        LockOwner::File(h) => h.to_u64(),
    }
}

fn hold(end: u64, kind: Option<bool>, owner: LockOwner) -> Seg {
    Seg {
        end,
        writer: (kind == Some(true)).then_some(owner),
        readers: if kind == Some(false) {
            vec![owner]
        } else {
            Vec::new()
        },
    }
}

fn byte(b: u64) -> LockRange {
    LockRange {
        start: b,
        end: b + 1,
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn others<S: LockSet>(n: u64) -> S {
    let mut s = S::default();
    for i in 0..n {
        s.set(byte(2 * i), Some(false), LockOwner::Posix(100 + i));
    }
    s
}

fn own<S: LockSet>(n: u64) -> S {
    let mut s = S::default();
    for i in 0..n {
        s.set(byte(2 * i), Some(true), LockOwner::Posix(1));
    }
    s
}

/// Median ns per call; past 1,024 locks fewer calls (`OPS * 1024 / n`) so a trial stays short.
fn time(n: u64, mut op: impl FnMut()) -> f64 {
    let ops = OPS.min(OPS * 1024 / n as usize);
    let mut trials: Vec<f64> = (0..TRIALS)
        .map(|_| {
            let t = Instant::now();
            for _ in 0..ops {
                op();
            }
            t.elapsed().as_nanos() as f64 / ops as f64
        })
        .collect();
    trials.sort_by(f64::total_cmp);
    trials[TRIALS / 2]
}

fn run<S: LockSet>(workload: &str, n: u64) -> f64 {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let me = LockOwner::Posix(7);
    match workload {
        "others" => {
            let mut s: S = others(n);
            time(n, || {
                let b = byte(2 * rng.below(n) + 1);
                assert!(!s.conflict(b, true, me));
                s.set(b, Some(true), me);
                s.set(b, None, me);
            })
        }
        "own" => {
            let mut s: S = own(n.max(2));
            let owner = LockOwner::Posix(1);
            time(n, || {
                let b = byte(2 * rng.below(n.max(2) - 1) + 1);
                assert!(!s.conflict(b, true, owner));
                s.set(b, Some(true), owner);
                s.set(b, None, owner);
            })
        }
        _ => {
            let s: S = others(n);
            time(n, || {
                black_box(s.conflict(byte(rng.below(2 * n)), true, me));
            })
        }
    }
}

/// Both representations must answer every probe alike before their timings mean anything.
fn check_agreement() {
    let (mut v, mut g) = (RangeLocks::default(), Segments::default());
    let mut rng = Rng(42);
    for _ in 0..20_000 {
        let owner = LockOwner::Posix(rng.below(3));
        let start = rng.below(64);
        let range = LockRange {
            start,
            end: start + 1 + rng.below(64 - start),
        };
        let kind = [None, Some(false), Some(true)][rng.below(3) as usize];
        let write = kind == Some(true);
        let blocked = LockSet::conflict(&v, range, write, owner);
        assert_eq!(blocked, g.conflict(range, write, owner));
        if !blocked || kind.is_none() {
            LockSet::set(&mut v, range, kind, owner);
            g.set(range, kind, owner);
        }
        for b in 0..64 {
            for o in 0..3 {
                let o = LockOwner::Posix(o);
                assert_eq!(
                    LockSet::conflict(&v, byte(b), true, o),
                    g.conflict(byte(b), true, o)
                );
                assert_eq!(
                    LockSet::conflict(&v, byte(b), false, o),
                    g.conflict(byte(b), false, o)
                );
            }
        }
    }
}

fn main() {
    check_agreement();
    println!("rvisor-kernel-fs file lock set benchmark");
    println!(
        "Host OS/arch: {} / {}, {TRIALS} trials x {OPS} ops (x 1024/n past 1024), median ns/op",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "{:<8} {:>6} {:>10} {:>10}",
        "workload", "n", "vec", "segments"
    );
    for workload in ["others", "own", "getlk"] {
        for n in [1u64, 4, 16, 64, 256, 1024, MAX_LOCK_RECORDS as u64] {
            let v = run::<RangeLocks>(workload, n);
            let g = run::<Segments>(workload, n);
            println!("{workload:<8} {n:>6} {v:>10.1} {g:>10.1}");
        }
    }
}
