//! Collections whose mutations require exclusive access through `&mut self`.
//!
//! The owner can borrow values directly. No reclamation guard is needed.
//! A collection can still move between threads when its contents are `Send`.
//!
//! ```
//! use starfish_core::data_structures::sequential::Treap;
//!
//! let mut deadlines = Treap::new();
//! deadlines.insert(1, "flush", 10);
//! deadlines.insert(2, "compact", 20);
//! deadlines.insert(1, "flush", 30);
//! assert_eq!(deadlines.get_min_priority_node(), Some((&2, &"compact", &20)));
//! ```

pub mod treap;

pub use treap::Treap;
