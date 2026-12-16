//! Ordered version index contract. Run the same checks on each adapter with
//! a fresh empty index per case. Transaction visibility is tested in mvcc_v2.

#![forbid(unsafe_code)]

mod contract;
mod fixtures;
mod list;

use fixtures::{DeferredList, Local};
use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
use std::ops::Bound::Unbounded;
use std::rc::Rc;

#[test]
fn composite_endpoints_are_real_ids() {
    assert_eq!(MvccKey::first(3), MvccKey::new(3, u64::MAX));
    assert_eq!(MvccKey::first(3).txn_id(), u64::MAX);
    assert_eq!(MvccKey::last(3), MvccKey::new(3, 0));
    assert_eq!(MvccKey::last(3).txn_id(), 0);
    assert!(MvccKey::last(3) < MvccKey::first(4));
}

#[test]
fn diagnostics_identify_the_writer() {
    let key = MvccKey::new("user", 7);
    assert_eq!(format!("{key:?}"), r#"MvccKey { key: "user", txn_id: 7 }"#);
}

#[test]
fn all_range_bounds_match_the_reference_order() {
    contract::bounds(&Local::new());
    contract::bounds(&DeferredList::new());
}

#[test]
fn duplicates_and_exact_removal_preserve_other_entries() {
    contract::mutations(&Local::new());
    contract::mutations(&DeferredList::new());
}

#[test]
fn retained_entry_survives_cursor_drop_and_removal() {
    contract::retained_entry(&Local::new());
    contract::retained_entry(&DeferredList::new());
}

#[test]
fn live_cursor_preserves_continuously_present_versions() {
    contract::live_cursor(&Local::new());
    contract::live_cursor(&DeferredList::new());
}

#[test]
fn live_cursor_never_repeats_a_reinserted_version() {
    contract::reinsert_during_scan(&Local::new());
    contract::reinsert_during_scan(&DeferredList::new());
}

#[test]
fn local_cursor_seeks_from_its_last_key_after_mutation() {
    let index = Local::new();
    for key in [1, 3] {
        assert!(index.insert(MvccEntry::new(MvccKey::last(key), Some(key))));
    }
    let mut scan = index.range(Unbounded, Unbounded);
    let first = scan.next().unwrap();
    assert!(index.delete(&first.key));
    for key in [1, 2] {
        assert!(index.insert(MvccEntry::new(MvccKey::last(key), None)));
    }
    assert_eq!(first.value, Some(1));
    assert_eq!(scan.map(|row| row.key.key).collect::<Vec<_>>(), [2, 3]);
}

#[test]
fn keys_and_values_can_borrow_from_different_owners() {
    let key = String::from("user");
    let value = String::from("write");
    contract::borrowed(&Local::new(), &key, &value);
    contract::borrowed(&DeferredList::new(), &key, &value);
}

#[test]
fn local_index_needs_neither_key_cloning_nor_thread_transfer() {
    #[derive(Eq, PartialEq, Ord, PartialOrd)]
    struct Key(Rc<str>);

    let index = Local::new();
    let value = Rc::new(123);
    let weak = Rc::downgrade(&value);
    let key = MvccKey::new(Key(Rc::from("user")), 7);
    assert!(index.insert(MvccEntry::new(key, Some(value))));
    let held = index.range(Unbounded, Unbounded).next().unwrap();
    assert!(index.delete(&held.key));
    assert_eq!(held.value.as_deref(), Some(&123));
    drop(held);
    assert!(weak.upgrade().is_none());
}
