//! Shared checks for any empty version index. Compare complete rows against
//! independent (user key, Reverse<writer ID>) ordering. Pair equality alone
//! would silently ignore a replaced value or a lost tombstone.

use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::ops::RangeBounds;

/// Deliberately lacks Clone, Default, Eq and Ord.
pub struct Payload(u16);

type Key = MvccKey<u8>;
type Row = (u8, u64, Option<u16>);

fn row(entry: &MvccEntry<u8, Payload>) -> Row {
    (
        entry.key.key,
        entry.key.txn_id(),
        entry.value.as_ref().map(|v| v.0),
    )
}

fn rows(index: &impl VersionIndex<u8, Payload>, start: Bound<Key>, end: Bound<Key>) -> Vec<Row> {
    index.range(start, end).map(|entry| row(&entry)).collect()
}

pub fn bounds(index: &impl VersionIndex<u8, Payload>) {
    assert!(index.range(Unbounded, Unbounded).next().is_none());
    let mut expected = BTreeMap::new();
    for (key, id, value) in [
        (2, 5, None),
        (1, 0, Some(10)),
        (2, u64::MAX, Some(21)),
        (3, u64::MAX, Some(31)),
        (2, 0, Some(20)),
        (1, u64::MAX, Some(11)),
        (3, 0, Some(30)),
    ] {
        assert!(index.insert(MvccEntry::new(Key::new(key, id), value.map(Payload))));
        expected.insert((key, Reverse(id)), value);
    }

    // Cross every kind of endpoint, including missing IDs, absent user
    // keys, reversed intervals and equal endpoints with exclusions.
    let mut bounds = vec![Unbounded];
    for k in [
        Key::last(0),
        Key::first(1),
        Key::last(1),
        Key::first(2),
        Key::new(2, 6),
        Key::new(2, 5),
        Key::new(2, 4),
        Key::last(2),
        Key::first(3),
        Key::last(3),
        Key::first(4),
    ] {
        bounds.extend([Included(k), Excluded(k)]);
    }
    for &start in &bounds {
        for &end in &bounds {
            let tuple = |k: Key| (k.key, Reverse(k.txn_id()));
            let range = (start.map(tuple), end.map(tuple));
            let want: Vec<_> = expected
                .iter()
                .filter(|(key, _)| range.contains(*key))
                .map(|(&(key, Reverse(id)), &value)| (key, id, value))
                .collect();
            assert_eq!(rows(index, start, end), want, "{start:?} .. {end:?}");
        }
    }
}

pub fn mutations(index: &impl VersionIndex<u8, Payload>) {
    let first = Key::first(2);
    let delete = Key::new(2, 7);
    let last = Key::last(2);
    let neighbor = Key::first(3);
    for (key, value) in [
        (delete, None),
        (last, Some(1)),
        (first, Some(2)),
        (neighbor, Some(3)),
    ] {
        assert!(index.insert(MvccEntry::new(key, value.map(Payload))));
    }
    assert!(!index.insert(MvccEntry::new(first, None)));
    assert!(!index.insert(MvccEntry::new(delete, Some(Payload(4)))));
    assert!(!index.insert(MvccEntry::new(last, Some(Payload(5)))));
    assert_eq!(
        rows(index, Included(first), Excluded(neighbor)),
        [(2, u64::MAX, Some(2)), (2, 7, None), (2, 0, Some(1))]
    );

    // A resolved group can be skipped even when the selected entry is a
    // tombstone. Selection by commit position belongs to the engine.
    assert_eq!(
        rows(index, Excluded(last), Unbounded),
        [(3, u64::MAX, Some(3))]
    );
    assert!(index.delete(&delete));
    assert!(!index.delete(&delete));
    assert!(!index.delete(&Key::new(3, 7)));
    assert_eq!(
        rows(index, Unbounded, Unbounded),
        [
            (2, u64::MAX, Some(2)),
            (2, 0, Some(1)),
            (3, u64::MAX, Some(3))
        ]
    );
}

pub fn retained_entry(index: &impl VersionIndex<u8, Payload>) {
    for id in [0, 1, 2] {
        assert!(index.insert(MvccEntry::new(Key::new(1, id), Some(Payload(42)))));
    }
    let old = {
        let mut cursor = index.range(Included(Key::new(1, 1)), Included(Key::last(1)));
        let held = cursor.next().unwrap();
        assert_eq!(row(&cursor.next().unwrap()), (1, 0, Some(42)));
        held
    };
    assert!(index.delete(&old.key));
    assert!(
        index
            .range(Included(old.key), Included(old.key))
            .next()
            .is_none()
    );
    assert_eq!(
        rows(index, Excluded(old.key), Included(Key::last(1))),
        [(1, 0, Some(42))]
    );
    assert_eq!(row(&old), (1, 1, Some(42)));

    // The old handle protects its payload, even if the same key now
    // identifies a tombstone in fresh lookups.
    assert!(index.insert(MvccEntry::new(old.key, None)));
    assert_eq!(
        rows(index, Included(old.key), Included(old.key)),
        [(1, 1, None)]
    );
    assert_eq!(row(&old), (1, 1, Some(42)));
}

pub fn live_cursor(index: &impl VersionIndex<u8, Payload>) {
    for k in [1, 2, 4, 5, 6] {
        assert!(index.insert(MvccEntry::new(Key::last(k), Some(Payload(k.into())))));
    }
    let mut scan = index.range(Unbounded, Excluded(Key::first(6)));
    assert_eq!(row(&scan.next().unwrap()), (1, 0, Some(1)));
    // A cursor may already have prefetched 2. It may or may not see 3.
    // Neither mutation may make it skip 4 or 5 or cross the upper bound.
    assert!(index.delete(&Key::last(2)));
    assert!(index.insert(MvccEntry::new(Key::last(3), None)));
    let rest: Vec<_> = scan.map(|entry| row(&entry)).collect();
    let tail = rest.strip_prefix(&[(2, 0, Some(2))]).unwrap_or(&rest);
    let tail = tail.strip_prefix(&[(3, 0, None)]).unwrap_or(tail);
    assert_eq!(tail, [(4, 0, Some(4)), (5, 0, Some(5))]);
    assert_eq!(
        rows(index, Included(Key::first(2)), Excluded(Key::first(4))),
        [(3, 0, None)]
    );
}

pub fn reinsert_during_scan(index: &impl VersionIndex<u8, Payload>) {
    for id in [3, 2, 1, 0] {
        assert!(index.insert(MvccEntry::new(Key::new(1, id), Some(Payload(42)))));
    }
    let key = Key::new(1, 2);
    let mut scan = index.range(Included(Key::first(1)), Excluded(Key::last(1)));
    assert_eq!(row(&scan.next().unwrap()), (1, 3, Some(42)));
    assert!(index.delete(&key));
    assert!(index.insert(MvccEntry::new(key, None)));
    let rest: Vec<_> = scan.map(|entry| row(&entry)).collect();
    // The replaced version was not continuously present. A cursor may
    // yield the prefetched row, the new tombstone, or neither, at most once.
    assert!(
        matches!(
            rest.as_slice(),
            [(1, 1, Some(42))] | [(1, 2, Some(42) | None), (1, 1, Some(42))]
        ),
        "unexpected scan tail {rest:?}"
    );
    assert_eq!(rows(index, Included(key), Included(key)), [(1, 2, None)]);
}

pub fn borrowed<'k, 'v>(index: &impl VersionIndex<&'k str, &'v str>, key: &'k str, value: &'v str) {
    let id = MvccKey::new(key, 1);
    assert!(index.insert(MvccEntry::new(id, Some(value))));
    let held = index.range(Included(id), Included(id)).next().unwrap();
    assert!(index.delete(&id));
    assert_eq!(held.key, id);
    assert_eq!(held.value, Some(value));
}
