# Cooperative collections on one reactor

**Status:** NOT IMPLEMENTED
**Crate:** starfish-core
**Key files:** `src/data_structures/mod.rs`, `src/guard/mod.rs`

One reactor owns a skip list. Several local tasks share it. A reader can
suspend while writing a row to a socket, and another task can update or
delete the same key before the write completes. The reader must keep the
row it started with. The writer must be able to finish without waiting for
the reader.

## Choosing an access model

The namespaces below are relative to `starfish_core::data_structures`.
The [current exports](../src/data_structures/mod.rs) include `sequential`
and `concurrent`. The first proposed `cooperative` collection is a skip list.

| Namespace | Who can write? | How a read stays valid | Example |
| --- | --- | --- | --- |
| `sequential` | An exclusive borrower through `&mut self` | Rust keeps a direct borrow valid and excludes conflicting writes | `sequential::Treap` for pending I/O deadlines |
| `cooperative` (proposed) | Local tasks on one reactor through `&self` | A local handle retains the selected entry across suspension | `cooperative::SkipList` for a shard index |
| `concurrent` | Threads sharing a collection through `&self` | The collection's guard protects reads during parallel mutations | `concurrent::SkipList` with `EpochGuard` or `DomainGuard` |

These examples describe ordered indexes. The concurrent MPSC queue has its
own producer and consumer handles. A sequential collection can move between
threads when its types allow it. Exclusive access is what matters there.

## A read that spans two writes

Consider an ordinary map containing key 42. Each lookup in the table starts
after the preceding operation has finished.

| Step | Task A | Task B | Fresh lookup of 42 |
| --- | --- | --- | --- |
| 1 | Obtain a protected handle to `v1` and suspend at `write(...).await` | | `v1` |
| 2 | Suspended | Replace `v1` with `v2` | `v2` |
| 3 | Suspended | Remove key 42 | Absent |
| 4 | Resume and read `v1` through the original handle | | Absent |

A new insertion of key 42 must leave A's read-only handle pointing to the
original entry. The handle protects that entry's lifetime. It gives A no
guarantee that the key is still present, or that a later write will see the
same value.

## Guard roles

The existing [guard API](../src/guard/mod.rs) separates three responsibilities.
The proposed local implementation keeps those responsibilities distinct.

| Role | Responsibility | Lifetime |
| --- | --- | --- |
| `Guard` | Select the reclamation policy and schedule destruction of retired storage | Stored by the collection |
| `ReadGuard` | Protect links and nodes while searching or advancing a cursor | One protected traversal |
| Result handle (`GuardRef` in this proposal) | Keep the returned entry readable independently of the traversal | Until the reader releases the result |

Today the associated type for a result handle is
[`Guard::GuardedRef`](../src/guard/mod.rs).
[`SortedCollection::find`](../src/data_structures/internal/sorted_collection.rs)
returns a protected result. For maps,
[`MapCollection::get`](../src/data_structures/hash/map_collection.rs) clones
the value. The concurrent [`SkipList<MapEntry<K, V>, G>`](../src/data_structures/sorted/skip_list.rs)
also has an inherent `get_ref` method that protects the value without cloning
it. The proposal is to offer the same choice on the cooperative skip list.
`GuardRef` names the role here. The public type name remains open.

The current `Guard` trait requires `Send + Sync` on the stored policy.
Its read tokens and results can have stricter thread affinity. A long-lived
epoch pin can delay reclamation throughout its domain.

The proposed local policy, `ReactorGuard`, needs a separate contract to
use non-atomic counters such as `Cell<usize>`. The concurrent implementations
keep their thread safety and [payload bounds](../README.md#payload-bounds).
The two skip lists can share operation names without sharing their node
layout or requiring the same internal traits.

## Local mutation and reclamation

[`Reactor::spawn`](../../starfish-reactor/src/reactor.rs) accepts local
futures without a `Send` bound. Tasks can share an `Rc` owning the shard.
The proposed collection and its read handles stay on the owner's thread
(`!Send` and `!Sync`). An external request passes owned data to the shard.
These bounds enforce thread confinement. They say nothing about when
the reactor shuts down. Each handle must own or borrow everything it
needs to read and release the entry. For example, an `Rc` can keep an
immutable entry alive after the index is gone. Releasing the protection
must work without looking up a running reactor or its thread-local state.
This keeps `starfish-core` independent of `starfish-reactor`.

Each search or mutation runs synchronously. A search borrows the links
for reading. A writer takes an exclusive structural borrow **before**
searching for predecessors and holds it until all link edits are complete.
For example, `RefCell` can enforce these borrows. A comparison that calls
back into the list to delete a saved predecessor must fail to acquire
the write borrow before touching any links. This also protects an ordinary
search against reentrant mutation. Release structural borrows before
suspending so B can write in step 2.

Project comparisons and destructors should never panic. External code can
still panic and the reactor can catch a task panic. Finish comparisons
and allocation before changing links. The link edits must be infallible
and call no user code. Release the structural borrow before dropping
detached values. This keeps the tower consistent without a rollback log.
A second panic from a destructor during unwinding can abort the process.

An implementation test should attempt the nested deletion from `cmp`
after a predecessor has been selected. Check that the nested mutation
cannot proceed and that all levels remain consistent, including when
the comparison unwinds.

The [concurrent skip list](../src/data_structures/sorted/skip_list.rs) stores
atomic links and performs compare-and-swap itself. Changing the guard alone
leaves those operations in place. A separate local implementation can
finish the whole tower before another task runs, so it has no need for the
concurrent `linked_height` handoff.

For a protected read, establish the result's protection **before** ending
the traversal's protection. An update publishes a replacement while retained
entries remain readable. Deletion unlinks the entry from every level. The
collection owns retirement. It can destroy detached storage exactly once,
after all traversals and result handles that could access it have ended.
Dropping a cancelled future releases its handles just like an ordinary
return. Once the OS accepts an I/O operation, the operation owner must keep
its buffers and state alive until the backend observes terminal completion,
even if cancellation was requested.

Per-entry local reference counts are a candidate for long reads. They can
limit retention to the entries readers actually hold. Waiting for one
reactor-wide count to reach zero can retain every deletion indefinitely
when reads overlap. The representation and cost of the local guard remain
open. A guard that always frees on unlink would invalidate A's read.

## Scans and snapshots

Holding an entry does not protect its successor. A scan can walk links under
short traversal protection, save an owned resume key, then release the
cursor before waiting. For an ordinary ascending scan, seek strictly after
the last returned key on resumption, even if that key has disappeared.
Writes between batches can affect subsequent results.

The proposed [storage adapter](../../starfish-storage/docs/mvcc-skiplist.md#versionindex)
uses an ordinary ordered collection of immutable entries. Both local and
concurrent lists must support unique insertion, exact removal and bounded
iteration with independently protected results. Storage supplies the
composite keys and translates user bounds. No MVCC types or transaction
logic belong in `starfish-core`.

A suspended MVCC scan needs its snapshot to remain registered. A result
handle alone cannot keep the rest of the snapshot available. Storage
resumes after all versions of a resolved user key, even for a tombstone.
