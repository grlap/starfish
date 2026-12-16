//! # starfish-db
//!
//! Planned assembly crate for a transactional database with stream processing.
//! The crate does not yet expose a database API or re-export its components.
//!
//! `starfish-storage` defines the ordered `VersionIndex` interface and entry types.
//! Its bounded MVCC visibility model runs only in tests. The storage engine,
//! stream protocol, distributed WAL servers and query layer are planned.
//!
//! See README.md for full architecture documentation.

#![forbid(unsafe_op_in_unsafe_fn)]

// Component crates will be re-exported here once implemented:
// pub use starfish_storage as storage;
// pub use starfish_stream as stream;
// pub use starfish_wal_server as wal_server;
// pub use starfish_query as query;
