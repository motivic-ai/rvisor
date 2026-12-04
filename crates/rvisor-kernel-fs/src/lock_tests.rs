use super::*;

const A: LockOwner = LockOwner::Posix(1);
const B: LockOwner = LockOwner::Posix(2);
const C: LockOwner = LockOwner::Posix(3);

fn r(start: u64, end: u64) -> LockRange {
    LockRange { start, end }
}

fn spans(l: &RangeLocks, owner: LockOwner) -> Vec<(u64, u64, bool)> {
    l.0.iter()
        .filter(|x| x.owner == owner)
        .map(|x| (x.range.start, x.range.end, x.write))
        .collect()
}

#[test]
fn flock_struct_round_trips_at_linux_offsets() {
    let fl = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_END as i16,
        l_start: -7,
        l_len: 1 << 40,
        l_pid: 4242,
    };
    let b = fl.encode();
    assert_eq!(&b[0..2], &1i16.to_le_bytes());
    assert_eq!(&b[2..4], &2i16.to_le_bytes());
    assert_eq!(&b[4..8], &[0; 4]);
    assert_eq!(&b[8..16], &(-7i64).to_le_bytes());
    assert_eq!(&b[16..24], &(1i64 << 40).to_le_bytes());
    assert_eq!(&b[24..28], &4242i32.to_le_bytes());
    assert_eq!(Flock::decode(&b), fl);
}

#[test]
fn flock_range_follows_linux_rules() {
    let f = |l_start, l_len| Flock {
        l_start,
        l_len,
        ..Flock::default()
    };
    assert_eq!(f(10, 5).range(0), Ok(r(10, 15)));
    assert_eq!(f(10, 0).range(0), Ok(r(10, LOCK_EOF)));
    assert_eq!(f(10, -4).range(0), Ok(r(6, 10)));
    assert_eq!(f(-2, 3).range(100), Ok(r(98, 101)));
    assert_eq!(f(-1, 1).range(0), Err(Errno::EINVAL));
    assert_eq!(f(3, -4).range(0), Err(Errno::EINVAL));
    assert_eq!(f(0, i64::MAX).range(0), Ok(r(0, LOCK_EOF - 1)));
    assert_eq!(f(1, i64::MAX).range(0), Ok(r(1, LOCK_EOF)));
    assert_eq!(f(2, i64::MAX).range(0), Err(EOVERFLOW));
    assert_eq!(f(i64::MAX, 1).range(1), Err(EOVERFLOW));
    let mut out = Flock::default();
    out.report(&RangeLock {
        range: r(5, LOCK_EOF),
        write: true,
        owner: A,
        pid: 9,
    });
    assert_eq!(
        (out.l_type, out.l_start, out.l_len, out.l_pid),
        (F_WRLCK, 5, 0, 9)
    );
}

#[test]
fn unlock_splits_and_relock_merges() {
    let mut l = RangeLocks::default();
    assert!(!l.set(r(0, 100), Some(true), A, 1));
    assert!(l.set(r(40, 60), None, A, 1));
    assert_eq!(spans(&l, A), [(0, 40, true), (60, 100, true)]);
    assert!(!l.set(r(40, 60), Some(true), A, 1));
    assert_eq!(spans(&l, A), [(0, 100, true)]);
    assert!(l.set(r(10, 20), Some(false), A, 1));
    assert_eq!(
        spans(&l, A),
        [(0, 10, true), (10, 20, false), (20, 100, true)]
    );
    assert!(!l.set(r(20, 30), Some(false), B, 2));
    assert!(l.set(r(0, LOCK_EOF), None, A, 1));
    assert_eq!(spans(&l, A), []);
    assert_eq!(spans(&l, B), [(20, 30, false)]);
}

#[test]
fn adjacent_same_type_merges_but_other_type_stays() {
    let mut l = RangeLocks::default();
    l.set(r(0, 10), Some(false), A, 1);
    l.set(r(20, 30), Some(false), A, 1);
    l.set(r(10, 20), Some(false), A, 1);
    assert_eq!(spans(&l, A), [(0, 30, false)]);
    l.set(r(30, 40), Some(true), A, 1);
    assert_eq!(spans(&l, A), [(0, 30, false), (30, 40, true)]);
}

#[test]
fn conflict_matrix() {
    let mut l = RangeLocks::default();
    l.set(r(0, 10), Some(false), A, 1);
    l.set(r(10, 20), Some(true), A, 1);
    assert_eq!(l.conflict(r(0, 10), false, B), None);
    assert_eq!(
        l.conflict(r(0, 10), true, B).map(|c| c.range),
        Some(r(0, 10))
    );
    assert_eq!(l.conflict(r(15, 16), false, B).map(|c| c.write), Some(true));
    assert_eq!(l.conflict(r(20, 30), true, B), None);
    assert_eq!(l.conflict(r(0, 20), true, A), None);
}

/// Random operations by three owners against a per-byte model.
#[test]
fn matches_byte_model_under_random_ops() {
    const N: usize = 48;
    let owners = [A, B, C];
    let mut model = [[None::<bool>; N]; 3];
    let mut l = RangeLocks::default();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    for _ in 0..20_000 {
        let o = next(3) as usize;
        let s = next(N as u64);
        let e = s + 1 + next(N as u64 - s);
        let kind = match next(3) {
            0 => None,
            1 => Some(false),
            _ => Some(true),
        };
        let range = r(s, e);
        let conflict = kind.and_then(|w| l.conflict(range, w, owners[o]));
        let model_conflict = kind.is_some_and(|w| {
            (s..e).any(|b| {
                (0..3).any(|p| p != o && model[p][b as usize].is_some_and(|held| held || w))
            })
        });
        assert_eq!(conflict.is_some(), model_conflict);
        if conflict.is_some() {
            continue;
        }
        let (before, growth) = (l.len(), l.growth(range, kind, owners[o]));
        l.set(range, kind, owners[o], o as i32);
        assert!(l.len() <= before + growth);
        for b in s..e {
            model[o][b as usize] = kind;
        }
        for w in l.0.windows(2) {
            assert!(w[0].range.start <= w[1].range.start);
        }
        for (p, owner) in owners.iter().enumerate() {
            let mine: Vec<_> = l.0.iter().filter(|x| x.owner == *owner).collect();
            for w in mine.windows(2) {
                assert!(w[0].range.end <= w[1].range.start);
                assert!(w[0].range.end < w[1].range.start || w[0].write != w[1].write);
            }
            for b in 0..N as u64 {
                let got = mine
                    .iter()
                    .find(|x| x.range.start <= b && b < x.range.end)
                    .map(|x| x.write);
                assert_eq!(got, model[p][b as usize]);
            }
        }
    }
}
