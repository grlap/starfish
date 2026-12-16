//! A sequential search tree ordered by key and a min-heap ordered by priority.
//!
//! The caller supplies priorities. Independent random priorities give expected
//! O(log n) operations. Correlated priorities can produce a linear tree.
//! In-order traversal stores pending ancestors in a vector. The tree uses
//! constant call stack space for operations and destruction as long as
//! comparisons and element destructors return normally.
//!
//! # Panics
//!
//! A comparison panic during mutation can lose entries or leave the minimum
//! below the root. Discard the tree if you catch such a panic. Unwinding
//! from a comparison or destructor can drop a chain of nodes recursively.

use std::cmp::Ordering;

type Link<K, V, P> = Option<Box<TreapNode<K, V, P>>>;

enum Side {
    Left,
    Right,
}

struct TreapNode<K, V, P> {
    key: K,
    value: V,
    priority: P,
    left: Link<K, V, P>,
    right: Link<K, V, P>,
}

/// A map with exclusive mutation and constant-time access to a minimum-priority entry.
///
/// # Borrowed entries
///
/// The iterative [`Drop`] implementation requires borrowed keys, values and
/// priorities to remain valid until the tree is dropped. Declare their owners
/// first so that Rust drops the tree before them.
///
/// ```
/// use starfish_core::data_structures::sequential::Treap;
///
/// let text = String::from("key");
/// let mut tree = Treap::new();
/// tree.insert(text.as_str(), 7, 1);
/// assert_eq!(tree.get(&"key"), Some(&7));
/// ```
///
/// The earlier implementation used automatic field destruction and accepted
/// the reverse declaration order for this example.
///
/// ```compile_fail,E0597
/// use starfish_core::data_structures::sequential::Treap;
///
/// let mut tree = Treap::new();
/// let text = String::from("key");
/// tree.insert(text.as_str(), 7, 1);
/// ```
pub struct Treap<K: Ord + Clone, V, P: Ord + Clone> {
    root: Link<K, V, P>,
}

impl<K: Ord + Clone, V, P: Ord + Clone> Treap<K, V, P> {
    /// Creates an empty tree.
    pub fn new() -> Self {
        Treap { root: None }
    }

    /// Checks if the treap contains a key.
    pub fn contains(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// Gets a reference to the value associated with a key.
    pub fn get(&self, key: &K) -> Option<&V> {
        let mut next = self.root.as_deref();
        while let Some(node) = next {
            next = match key.cmp(&node.key) {
                Ordering::Less => node.left.as_deref(),
                Ordering::Greater => node.right.as_deref(),
                Ordering::Equal => return Some(&node.value),
            };
        }
        None
    }

    /// Inserts a key or replaces its value and priority. An equal key keeps
    /// the original key object, even when the entry moves to a new depth.
    pub fn insert(&mut self, key: K, value: V, priority: P) {
        // Skip ancestors that will stay above the new entry.
        let mut link = &mut self.root;
        while let Some(node) = link.as_ref() {
            if priority < node.priority {
                break;
            }
            let order = key.cmp(&node.key);
            if order == Ordering::Equal {
                let target = Self::sift_down(link, Some(&priority));
                let node = target.as_mut().expect("sifting preserves the target");
                node.priority = priority;
                node.value = value;
                return;
            }
            let node = link.as_mut().expect("visited node");
            link = if order == Ordering::Less {
                &mut node.left
            } else {
                &mut node.right
            };
        }

        Self::insert_above(link, key, value, priority);
    }

    // This key outranks every entry in the remaining subtree.
    fn insert_above(link: &mut Link<K, V, P>, key: K, value: V, priority: P) {
        // A left turn puts the current node on the larger side. Its
        // right child stays attached. A right turn is symmetric.
        let (mut left, mut right) = (None, None);
        let (mut smaller, mut larger) = (&mut left, &mut right);
        while let Some(node) = link.as_ref() {
            let side = match key.cmp(&node.key) {
                Ordering::Less => Side::Left,
                Ordering::Greater => Side::Right,
                Ordering::Equal => break,
            };
            let mut node = link.take().expect("visited node");
            match side {
                Side::Left => {
                    *link = node.left.take();
                    larger = &mut larger.insert(node).left;
                }
                Side::Right => {
                    *link = node.right.take();
                    smaller = &mut smaller.insert(node).right;
                }
            }
        }
        if let Some(node) = link {
            *smaller = node.left.take();
            *larger = node.right.take();
            node.left = left;
            node.right = right;
            node.priority = priority;
            node.value = value;
        } else {
            *link = Some(Box::new(TreapNode {
                key,
                value,
                priority,
                left,
                right,
            }));
        }
    }

    // For removal, stop as soon as the target has at most one child.
    // For replacement, stop when both children respect the new priority.
    fn child_to_promote(
        left: Option<&TreapNode<K, V, P>>,
        right: Option<&TreapNode<K, V, P>>,
        priority: Option<&P>,
    ) -> Option<Side> {
        match (left, right, priority) {
            (Some(l), Some(r), None) => Some(if l.priority < r.priority {
                Side::Left
            } else {
                Side::Right
            }),
            (Some(l), r, Some(p))
                if l.priority < *p && r.is_none_or(|r| l.priority <= r.priority) =>
            {
                Some(Side::Left)
            }
            (_, Some(r), Some(p)) if r.priority < *p => Some(Side::Right),
            _ => None,
        }
    }

    fn sift_down<'a>(
        mut link: &'a mut Link<K, V, P>,
        priority: Option<&P>,
    ) -> &'a mut Link<K, V, P> {
        while let Some(node) = link.as_ref() {
            let Some(side) =
                Self::child_to_promote(node.left.as_deref(), node.right.as_deref(), priority)
            else {
                break;
            };
            link = Self::rotate(link, side);
        }
        link
    }

    // Promote one child and return the link to the demoted node.
    fn rotate(link: &mut Link<K, V, P>, side: Side) -> &mut Link<K, V, P> {
        let mut root = link.take().expect("rotation needs a root");
        match side {
            Side::Left => {
                let mut child = root.left.take().expect("left child to promote");
                root.left = child.right.take();
                child.right = Some(root);
                &mut link.insert(child).right
            }
            Side::Right => {
                let mut child = root.right.take().expect("right child to promote");
                root.right = child.left.take();
                child.left = Some(root);
                &mut link.insert(child).left
            }
        }
    }

    /// Removes the entry with the given key and returns its value.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let mut link = &mut self.root;
        loop {
            match key.cmp(&link.as_ref()?.key) {
                Ordering::Less => link = &mut link.as_mut()?.left,
                Ordering::Greater => link = &mut link.as_mut()?.right,
                Ordering::Equal => break,
            }
        }
        let target = Self::sift_down(link, None);
        let node = target.take().expect("sifting preserves the target");
        *target = node.left.or(node.right);
        Some(node.value)
    }

    /// Returns an entry with the lowest priority, or `None` for an empty tree.
    pub fn get_min_priority_node(&self) -> Option<(&K, &V, &P)> {
        let root = self.root.as_ref()?;
        Some((&root.key, &root.value, &root.priority))
    }

    /// Visits every entry in ascending key order.
    pub fn in_order_traversal(&self, visit: impl Fn(&K, &V, &P)) {
        let mut stack = Vec::new();
        let mut next = self.root.as_deref();
        loop {
            while let Some(node) = next {
                stack.push(node);
                next = node.left.as_deref();
            }
            let Some(node) = stack.pop() else { return };
            visit(&node.key, &node.value, &node.priority);
            next = node.right.as_deref();
        }
    }
}

impl<K: Ord + Clone, V, P: Ord + Clone> Drop for Treap<K, V, P> {
    fn drop(&mut self) {
        // Rotate left children onto the right spine, then detach one node
        // at a time. This needs neither comparisons nor a stack of nodes.
        while let Some(root) = self.root.as_mut() {
            if root.left.is_some() {
                Self::rotate(&mut self.root, Side::Left);
            } else {
                self.root = root.right.take();
            }
        }
    }
}

impl<K: Ord + Clone, V, P: Ord + Clone> Default for Treap<K, V, P> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify both BST ordering and min-heap priority invariants for the entire tree.
    fn assert_invariants<K: Ord + Clone + std::fmt::Debug, V, P: Ord + Clone + std::fmt::Debug>(
        treap: &Treap<K, V, P>,
    ) {
        fn check<K: Ord + Clone + std::fmt::Debug, V, P: Ord + Clone + std::fmt::Debug>(
            node: &Option<Box<TreapNode<K, V, P>>>,
            min_key: Option<&K>,
            max_key: Option<&K>,
            parent_priority: Option<&P>,
        ) {
            let Some(n) = node else { return };

            // BST property: min_key < n.key < max_key
            if let Some(min) = min_key {
                assert!(
                    n.key > *min,
                    "BST violation: {:?} should be > {:?}",
                    n.key,
                    min
                );
            }
            if let Some(max) = max_key {
                assert!(
                    n.key < *max,
                    "BST violation: {:?} should be < {:?}",
                    n.key,
                    max
                );
            }

            // Min-heap property: parent.priority <= child.priority
            if let Some(pp) = parent_priority {
                assert!(
                    n.priority >= *pp,
                    "Heap violation: node {:?} priority {:?} < parent priority {:?}",
                    n.key,
                    n.priority,
                    pp
                );
            }

            check(&n.left, min_key, Some(&n.key), Some(&n.priority));
            check(&n.right, Some(&n.key), max_key, Some(&n.priority));
        }

        check(&treap.root, None, None, None);
    }

    #[test]
    fn reinsert_repairs_the_heap_in_both_directions() {
        let mut treap = Treap::new();
        treap.insert(10, "first", 10);
        treap.insert(20, "second", 20);

        treap.insert(10, "later", 99);
        assert_eq!(treap.get_min_priority_node(), Some((&20, &"second", &20)));
        assert_eq!(treap.get(&10), Some(&"later"));
        assert_invariants(&treap);

        treap.insert(10, "earlier", 5);
        assert_eq!(treap.get_min_priority_node(), Some((&10, &"earlier", &5)));
        assert_invariants(&treap);

        treap.insert(10, "same priority", 5);
        assert_eq!(treap.remove(&10), Some("same priority"));
        assert!(!treap.contains(&10));
        assert_invariants(&treap);
    }

    #[test]
    fn reinsert_sifts_through_both_subtrees_and_tied_priorities() {
        let mut treap = Treap::new();
        for (key, priority) in [(4, 1), (2, 2), (6, 3), (3, 4), (5, 4)] {
            treap.insert(key, key, priority);
        }

        // Moving 4 down first promotes 2, then 6, then one of the tied children.
        treap.insert(4, 40, 9);
        assert_eq!(treap.get_min_priority_node(), Some((&2, &2, &2)));
        assert_invariants(&treap);

        // An internal node can also move down without changing the minimum.
        treap.insert(6, 60, 8);
        assert_eq!(treap.get_min_priority_node(), Some((&2, &2, &2)));
        assert_invariants(&treap);
        for (key, value) in [(4, 40), (6, 60), (2, 2), (3, 3), (5, 5)] {
            assert_eq!(treap.remove(&key), Some(value));
            assert_invariants(&treap);
        }
        assert_eq!(treap.get_min_priority_node(), None);
    }

    #[test]
    fn lowering_priority_promotes_a_deep_entry_and_keeps_the_original_key() {
        use std::rc::Rc;

        let mut tree = Treap::new();
        for i in 1..8 {
            tree.insert(Rc::new(i), i, i);
        }
        let original = Rc::new(8);
        tree.insert(original.clone(), 8, 8);
        tree.insert(Rc::new(8), 80, 0);

        let (key, value, priority) = tree.get_min_priority_node().unwrap();
        assert!(Rc::ptr_eq(key, &original));
        assert_eq!((*value, *priority), (80, 0));
        assert_invariants(&tree);
    }

    #[test]
    fn mixed_updates_match_a_seeded_btree_map() {
        use std::cell::RefCell;
        use std::collections::BTreeMap;

        let mut rng = fastrand::Rng::with_seed(0x5eed);
        let mut tree = Treap::new();
        let mut model = BTreeMap::new();
        for value in 0..4096 {
            let key = rng.u32(0..41);
            if rng.u8(0..4) == 0 {
                assert_eq!(tree.remove(&key), model.remove(&key).map(|(v, _)| v));
            } else {
                // A small priority range makes ties and repeated updates common.
                let priority = rng.u32(0..13);
                tree.insert(key, value, priority);
                model.insert(key, (value, priority));
            }

            assert_invariants(&tree);
            let entries = RefCell::new(Vec::new());
            tree.in_order_traversal(|k, v, p| entries.borrow_mut().push((*k, (*v, *p))));
            assert!(
                model
                    .iter()
                    .map(|(&k, &vp)| (k, vp))
                    .eq(entries.into_inner())
            );
            let minimum = tree.get_min_priority_node();
            assert_eq!(
                minimum.map(|(_, _, p)| p),
                model.values().map(|(_, p)| p).min()
            );
            if let Some((k, v, p)) = minimum {
                assert_eq!(model.get(k), Some(&(*v, *p)));
            }
        }
    }

    #[test]
    fn each_value_drops_once_after_replacement_removal_and_teardown() {
        use std::cell::Cell;

        struct Value<'a>(&'a Cell<u32>);
        impl Drop for Value<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = [const { Cell::new(0) }; 9];
        let mut tree = Treap::new();
        for (i, key) in [4, 2, 6, 1, 3, 5, 7].into_iter().enumerate() {
            tree.insert(key, Value(&drops[i]), i + 1);
        }

        // Split above the root, then move the same key back down by rotation.
        tree.insert(3, Value(&drops[7]), 0);
        assert_eq!(drops[4].get(), 1);
        tree.insert(3, Value(&drops[8]), 9);
        assert_eq!(drops[7].get(), 1);

        let removed = tree.remove(&4).unwrap();
        assert_invariants(&tree);
        assert_eq!(drops.each_ref().map(Cell::get), [0, 0, 0, 0, 1, 0, 0, 1, 0]);
        drop(tree);
        // The caller still owns the value returned by remove.
        assert_eq!(drops.each_ref().map(Cell::get), [0, 1, 1, 1, 1, 1, 1, 1, 1]);
        drop(removed);
        assert_eq!(drops.each_ref().map(Cell::get), [1; 9]);
    }

    #[test]
    fn correlated_addresses_and_deadlines_fit_on_a_small_stack() {
        use std::cell::Cell;
        use std::time::{Duration, UNIX_EPOCH};

        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                const N: usize = 32_768;
                let storage = vec![0u8; N + 1];
                let deadline = |i| UNIX_EPOCH + Duration::from_millis(i as u64);
                for mirror in [false, true] {
                    let key =
                        |i: usize| std::ptr::from_ref(&storage[if mirror { N - i } else { i }]);
                    let mut tree = Treap::new();
                    // Build the same spine in linear time by inserting the earliest deadline last.
                    for i in (0..N).rev() {
                        tree.insert(key(i), i, deadline(i + 1));
                    }
                    tree.insert(key(N), N, deadline(N + 1));
                    assert!(tree.contains(&key(N)));
                    assert_eq!(tree.get(&key(N)), Some(&N));
                    assert_eq!(tree.remove(&key(N)), Some(N));
                    assert!(!tree.contains(&key(N)));

                    // Promote the deepest entry, then add a later deadline on
                    // its other side. Removing the root now promotes the whole
                    // original spine before the target has only one child.
                    tree.insert(key(N - 1), N, deadline(0));
                    assert_eq!(
                        tree.get_min_priority_node(),
                        Some((&key(N - 1), &N, &deadline(0)))
                    );
                    tree.insert(key(N), N, deadline(N + 1));
                    assert_eq!(tree.remove(&key(N - 1)), Some(N));
                    assert_eq!(
                        tree.get_min_priority_node(),
                        Some((&key(0), &0, &deadline(1)))
                    );

                    let count = Cell::new(0);
                    tree.in_order_traversal(|k, v, p| {
                        let position = if mirror {
                            N - 1 - count.get()
                        } else {
                            count.get()
                        };
                        // The last entry in deadline order is now N instead of N - 1.
                        let i = if position == N - 1 { N } else { position };
                        assert_eq!((*k, *v, *p), (key(i), i, deadline(i + 1)));
                        count.set(count.get() + 1);
                    });
                    assert_eq!(count.get(), N);
                    drop(tree);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn reinsert_sifts_down_deep_spines_in_both_directions() {
        const DEPTH: i32 = 32_768;
        for sign in [1, -1] {
            let mut treap = Treap::new();
            let root_key = sign * DEPTH;
            treap.insert(root_key, -1, 0);
            // Each insert splits the subtree below the root. The previous
            // children form a long inward chain under the new child.
            for i in (0..DEPTH).rev() {
                treap.insert(sign * i, i, i + 1);
            }

            treap.insert(root_key, DEPTH, DEPTH + 1);

            let mut next = treap.root.as_deref();
            for i in 0..=DEPTH {
                let node = next.unwrap();
                assert_eq!((node.key, node.value, node.priority), (sign * i, i, i + 1));
                assert_eq!(node.left.is_some(), sign < 0 && i < DEPTH);
                assert_eq!(node.right.is_some(), sign > 0 && i < DEPTH);
                next = node.left.as_deref().or(node.right.as_deref());
            }
        }
    }

    #[test]
    fn verify_min_priority_node() {
        let mut treap = Treap::new();

        assert_eq!(None, treap.get_min_priority_node());

        treap.insert(5, "five", 50);
        assert_eq!(Some((&5, &"five", &50)), treap.get_min_priority_node());

        treap.insert(2, "two", 20);
        assert_eq!(Some((&2, &"two", &20)), treap.get_min_priority_node());

        treap.insert(7, "seven", 70);
        assert_eq!(Some((&2, &"two", &20)), treap.get_min_priority_node());

        treap.insert(1, "one", 10);
        assert_eq!(Some((&1, &"one", &10)), treap.get_min_priority_node());

        treap.insert(4, "four", 40);
        assert_eq!(Some((&1, &"one", &10)), treap.get_min_priority_node());

        assert!(treap.contains(&5));
        assert!(!treap.contains(&6));
        assert_invariants(&treap);

        // Remove min-priority element, verify invariants hold
        let (key, _, _) = treap.get_min_priority_node().unwrap();
        assert_eq!(&1, key);
        assert_eq!(Some("one"), treap.remove(&key.clone()));
        assert_invariants(&treap);

        let (key, _, _) = treap.get_min_priority_node().unwrap();
        assert_eq!(&2, key);
        assert_eq!(Some("two"), treap.remove(&key.clone()));
        assert_invariants(&treap);
    }

    #[test]
    fn remove_twice() {
        let mut treap = Treap::new();

        treap.insert(5, "five", 50);
        treap.insert(2, "two", 20);
        treap.insert(7, "seven", 70);

        assert_eq!(Some("five"), treap.remove(&5));
        assert_eq!(None, treap.remove(&5));
        assert_invariants(&treap);
    }

    #[test]
    fn verify_contains() {
        let mut treap = Treap::new();

        treap.insert(1, "one", 1);
        treap.insert(2, "two", 2);
        treap.insert(3, "three", 3);

        assert!(treap.contains(&2));
        assert!(!treap.contains(&5));
    }

    #[test]
    fn verify_gets() {
        let mut treap = Treap::new();

        treap.insert(100, "100", 100);
        treap.insert(200, "200", 200);
        treap.insert(300, "300", 300);

        assert_eq!(Some(&"200"), treap.get(&200));
    }

    #[test]
    fn remove_root_with_two_children() {
        let mut treap = Treap::new();

        // Build a tree where root has two children
        treap.insert(5, "five", 10); // root (lowest priority)
        treap.insert(3, "three", 30);
        treap.insert(7, "seven", 20);
        treap.insert(1, "one", 50);
        treap.insert(4, "four", 40);
        treap.insert(6, "six", 60);
        treap.insert(9, "nine", 35);
        assert_invariants(&treap);

        // Remove root - this exercises Case 3 (two children)
        assert_eq!(Some("five"), treap.remove(&5));
        assert_invariants(&treap);
        assert!(!treap.contains(&5));

        // All other keys still present
        assert!(treap.contains(&3));
        assert!(treap.contains(&7));
        assert!(treap.contains(&1));
        assert!(treap.contains(&4));
        assert!(treap.contains(&6));
        assert!(treap.contains(&9));

        // Min priority should now be 7/seven (priority 20)
        let (key, _, priority) = treap.get_min_priority_node().unwrap();
        assert_eq!(&7, key);
        assert_eq!(&20, priority);
    }

    #[test]
    fn remove_all_elements() {
        let mut treap = Treap::new();

        treap.insert(5, 5, 50);
        treap.insert(3, 3, 30);
        treap.insert(8, 8, 80);
        treap.insert(1, 1, 10);
        treap.insert(4, 4, 40);
        treap.insert(7, 7, 70);
        treap.insert(9, 9, 90);

        // Remove all in an order that forces various rotation patterns
        for &key in &[5, 1, 9, 3, 7, 4, 8] {
            assert_eq!(Some(key), treap.remove(&key));
            assert_invariants(&treap);
            assert!(!treap.contains(&key));
        }

        assert_eq!(None, treap.get_min_priority_node());
    }
}
