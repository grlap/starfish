# MVCC via Flatten Skip List

**Status:** IN PROGRESS
**Crate:** starfish-storage
**Key files:** `starfish-storage/src/mvcc.rs`, `starfish-storage/tests/version_index/contract.rs`, `starfish-core/src/data_structures/pair.rs`, `starfish-core/src/data_structures/sorted/skip_list.rs`

One MVCC implementation can use an ordered index shared by tasks on one
reactor or by threads across reactors. A second choice determines who
coordinates transactions. The [ordered version interface](../src/mvcc.rs)
and the concurrent skip list exist today. The engine, the
[cooperative skip list](../../starfish-core/docs/cooperative-collections.md)
and both production storage adapters are planned.
The [bounded V2 model](VERIFICATION.md#3-running-the-v2-model) exercises
the visibility and cleanup rules using an in-memory ordered index.

## One MVCC engine

Consider a shard that moves from a shared index to a reactor-local index.
The reader still has to find the latest visible commit for a key, even
when the transactions committed out of start order. Put that algorithm
in `starfish-storage` once. Specialize it over two types at compile time.

| Component | Responsibility |
| --- | --- |
| `MvccEngine<I, C>` | Apply private writes, select visible versions, interpret tombstones, decide conflicts and determine which versions are eligible for compaction. |
| `MvccIndex<I>` | Translate user keys to composite bounds and group ordered versions for both point reads and scans. |
| `I: VersionIndex<K, V>` | Store immutable versions, return protected entries in order and remove an exact version from lookup. The collection owns unlinking and reclamation. |
| Transaction coordinator `C` | Allocate transaction IDs, register snapshots, resolve commit status and serialize validation, decisions, publication and reclamation of history where they conflict. |

The engine owns the rules. The coordinator must keep their inputs valid
through the decision. For example, checking for a conflicting write and
later publishing without excluding an intervening writer would break
snapshot isolation. Local tasks can interleave at an I/O wait too.

| Deployment | Version index `I` | Transaction coordination `C` |
| --- | --- | --- |
| One independent shard | Cooperative | Local to the owner reactor |
| Shards sharing transaction history | Cooperative on each owner | Shared commit order, status and snapshot registration |
| One index accessed from multiple threads | Concurrent | Shared across participating threads |

Every index contributing to a snapshot must use the same transaction
identity and commit order for that snapshot. In the hybrid case the
owner performs the lookup. Only owned data or messages cross threads.
Sharing the coordinator does not make local entries transferable.
The [threading model](#threading-model-shared-everything-vs-thread-per-core)
describes placement. The cross-shard commit protocol remains open.

## Approach: Flatten (Composite Key)

Each transaction has a unique ID assigned at begin. Store at most one
version per user key and transaction. Sorting by `(key, !txn_id)` groups
versions by key, with the highest transaction ID first. The ID identifies
the writer. The commit log (CLOG) determines visibility.

```text
(key=5, txn_id=100) → Some(val_c)
(key=5, txn_id=50)  → Some(val_b)
(key=5, txn_id=10)  → Some(val_a)
(key=7, txn_id=80)  → Some(val_d)
(key=9, txn_id=90)  → None            ← tombstone
(key=9, txn_id=30)  → Some(val_e)
```

### Why flatten over nested?

| | Nested `SkipList<K, Chain<V>>` | Flatten `SkipList<(K, !txn_id), V>` |
|---|---|---|
| Find a key | O(log n) to the chain head | O(log k) to the first version |
| Select a committed value | Check the chain for visibility | Check the key's versions for visibility |
| Compaction | Unlink obsolete versions from a chain | Remove individual composite keys |
| Implementation | Two data structures | Single skip list |
| Memory per version | Pointer overhead per chain node | Key bytes duplicated |

Here `n` counts user keys and `k` counts all indexed versions. The flat
layout lets compaction remove an individual version by composite key.

## Core Types

### MvccKey

The [storage module](../src/mvcc.rs) defines `MvccKey<K>`. It stores the
user key and the complemented transaction ID, in that field order.
`MvccKey::new(key, txn_id)` encodes the ID and `txn_id()` decodes it.
`first(key)` and `last(key)` name the two inclusive endpoints of a group.
They can match real versions written by `u64::MAX` and zero.

### MvccValue

`MvccValue<V>` is `Option<V>`. A stored `None` represents a logical delete.
`MvccEntry<K, V>` is a [`Pair`](../../starfish-core/src/data_structures/pair.rs)
of the composite key and the payload. Equality and ordering ignore the
payload, so checking an entry's value requires a separate comparison.

### VersionIndex

[`VersionIndex<K, V>`](../src/mvcc.rs) is the public storage interface.
The proposed engine wraps a concrete implementation `I` and takes a
transaction coordinator `C`.

```rust
struct MvccIndex<I>(I);

struct MvccEngine<I, C> {
    index: MvccIndex<I>,
    coordinator: C,
}
```

- `insert` stores one version. The engine tracks its pending status separately.
  If the composite key is present, insertion returns false and leaves
  the entry intact. Once removed, the key is available for insertion
  again. The [transaction retry rules](#retrying-a-transaction-id) still
  forbid re-executing a transaction. A logical update inserts a new
  value and a logical delete inserts a tombstone.
- `delete` removes one exact composite key for abort cleanup or compaction.
  It returns true if this call made that version absent from fresh lookups,
  false if it was already absent. Other versions of the user key remain.
  In the concurrent list the level-zero mark takes effect before physical
  unlinking. An inserter still building the tower may finish that work.
  A cursor or result handle may still hold the old entry, even after
  another insertion under the same key.
- `range` accepts owned included, excluded or unbounded endpoints. A reversed
  range is empty. Equal endpoints select one possible version only if both
  are included. Results are strictly ordered by composite key. A version
  present throughout the scan must be returned if in range. Overlapping
  changes may or may not appear. The engine must ensure that every version
  required by the registered snapshot remains discoverable during the
  scan. Newer or pending entries may also appear.
  The engine filters them using the same [visibility rule](#point-reads-and-visibility).

Keep key ordering stable while the adapter or a cursor can compare or
return the key, including after logical removal. A cursor can still
compare a prefetched entry against its upper bound. Keep both endpoints
stable for the entire scan.

For a point read of key 42, include both `MvccKey::first(42)` and
`MvccKey::last(42)`. These span the entire group because the stored
version runs from zero to `u64::MAX`. For user keys in `[42, 50)`, start
at the first version of 42 and exclude the first version of 50. Resume
after a resolved key by excluding its last possible composite key.
The shared `MvccIndex` uses `K: Ord + Clone` for this interface. A point
read from `&K` needs two owned endpoints. A scan also needs owned keys
to preserve its upper bound and resume from a borrowed entry. The
underlying trait can still accept owned bounds with just `K: Ord`.

An `EntryRef` protects its entry independently of the iterator. Retain
the winner before dropping the cursor. The concurrent adapter can return
the existing guarded pair from `SortedCollection::range`. Map each owned
endpoint with `bound.map(|key| Pair::new(key, None))`. This preserves its
inclusion and moves the key. For `delete(&key)`, this adapter needs
`K: Clone` to build a temporary search pair from the borrowed composite
key. The cooperative adapter can return a local handle. Neither path
needs to clone `V` for a protected read.

The trait imposes no common `Guard`, `Send` or `Sync` bound. The existing
[`SortedCollection`](../../starfish-core/src/data_structures/internal/sorted_collection.rs)
uses `SortedCollectionInternal::Guard`, whose policy requires `Send + Sync`.
Keep those bounds on the concurrent implementation. The local adapter
can use its own protection and link representation. Neither collection
depends on storage types.

### Snapshot and commit order

The [V2 model](VERIFICATION.md) needs an unambiguous reference result.
Give each committed transaction a unique position in commit order.
A snapshot records an **exclusive** cutoff at the end of a fully published
prefix. A transaction that commits later cannot acquire a position below
an existing cutoff. A transaction that began earlier can still be pending
or aborted.

In this model the CLOG maps each transaction ID to pending, aborted or
committed at a position. Snapshot registration must protect the versions
and metadata required by the reader before compaction can discard them.
The physical representation of commit order and how to capture and
register the snapshot atomically remain open.

The commit decision fixes the position. Record the transaction ID and
position together so WAL recovery and live readers use the same order.
Under the strict policy, a decision becomes durable only when its record
and all earlier decisions and writes form a recoverable prefix. A record
for position 9 can reach storage while 8 is missing. Recovery stops at
7 in that case, and a retry cannot infer success from record 9 alone.
Publish only a contiguous prefix of complete decisions. If position 9
is ready before position 8, readers must wait for the gap to close before
they can see 9. They can still open snapshots of the earlier prefix.
The reference model assigns positions only to committed transactions.

Create the pending status before installing the first entry. Keep the
status and any commit position available as long as any version, cursor
or retained handle can still require that lookup. This includes entries
that have already been unlinked. For example, a scan can cache a pending
entry, then its writer can abort and cleanup can unlink it. The scan must
still resolve the status as aborted and continue to the older version.
An entry guard protects the allocation. Storage must separately retain
the CLOG information. A missing status is a protocol error.

## Query Patterns

### Point reads and visibility

Both point reads and scans use the same rule for one user key. Start at
`MvccKey::first(key)` and examine the matching group. Keep the winning
entry protected as the cursor advances.

For a sharded index, `CLOG` here is the serving participant's view of
the common transaction decision. Each shard must be able to serve the
same registered cutoff before answering. [V2](VERIFICATION.md#3-running-the-v2-model)
uses one key per shard, so it looks up status by key and transaction ID.

```text
committed_entry(group, snapshot):
    winner = absent
    for entry in group:
        status = CLOG[entry.key.txn_id()]
        if status is pending or aborted: continue
        if status.position >= snapshot.cutoff: continue
        if winner is absent or status.position > winner.position:
            winner = (status.position, protected handle to entry)
    return winner
```

A latest committed read uses a fresh registered snapshot. A repeatable
read reuses its transaction's snapshot. Both report the key as absent
if no version wins or the **winning** version is a tombstone. An invisible
tombstone never hides an older committed value. Keep the handle for the
duration of any borrow, including across I/O, or copy the value.

For example, suppose transaction 30 published a value at position 7 and
transaction 80 has installed a pending tombstone for the same key. Both
a point read and a scan at cutoff 8 see the value. If transaction 80
commits at position 8, the old snapshot still sees the value and a fresh
snapshot at cutoff 9 sees no row. If it aborts, the value stays visible.

### Range scan (snapshot read)

Scan user keys in `[start, end)`. Group adjacent versions by user key and
apply `committed_entry` to each group. Emit at most one protected value per
key. Preserve the first entry of the next group when looking ahead. For
transactional reads, merge the [private writes](#write-operations) in key
order before filtering tombstones. This also includes newly inserted keys
that have no committed version.

The concurrent index can provide the stream of protected entries via
`SortedCollectionRange`. The proposed cooperative index follows the same
visibility rules. Neither index can infer commit order from start IDs
alone. Stopping at the first visible entry would require a proof that the
index and conflict rules put the winning version first.

### Cost of the reference lookup

With `k` indexed versions and `r` versions inspected, an expected
O(log k) seek is followed by O(r) traversal and `r` status checks. That
includes invisible versions and tombstones, even for an empty result.
Merging a transaction's writes also visits its private keys in the range.

### Cursor protection and suspension

A concurrent [range iterator](../../starfish-core/src/data_structures/internal/sorted_collection.rs)
keeps a read guard for traversal. Each yielded item acquires protection
before the traversal guard can be released. Dropping the iterator therefore
leaves previously returned items usable within their lifetimes.

`MvccIndex` uses the same batching rule for both adapters. Limit each
batch by **versions examined** so even a single key with many versions
does not keep one traversal guard indefinitely. Before `.await` or at a
batch boundary, save the progress below and drop the iterator. Open a new
`VersionIndex::range` with the original upper bound, registered snapshot
and private write view still in force.

- After resolving key `k`, start at `Excluded(MvccKey::last(k))`. This
  skips the entire group even when the winning entry was a tombstone.
- Within a group, save the protected winner so far and its commit position.
  Clone the last **processed** composite key while it is protected. Resume
  at `Excluded(last_processed)` even if cleanup has since removed it.
  A prefetched entry does not count as processed.

The concurrent list also offers `repin_with`, which re-seeks inclusively
from the next pending entry. The shared engine only needs `range`. Never
follow a saved node pointer after dropping a cursor. A retained result
can still pin its epoch domain. For a long wait, an owned copy of the
candidate can release that pin when the application supports copying.
Keep the snapshot registered until the scan has finished using the copy.
Releasing a pin changes memory protection alone. The copied candidate
can still affect which row the scan emits.

## Write Operations

A transaction keeps an ordered private write set keyed by user key. A
put or update stores the new value, and a delete stores a tombstone.
Each operation replaces the previous private write for that key. A point
read consults this set first. A scan uses a stable view of the set for
that statement. A private write overrides any committed result for the
same key, including when the write is a tombstone.

| Operations on one key | Writer reads | Pending entry installed during preparation |
| --- | --- | --- |
| Put A, put B | B | One value B |
| Put A, delete | Absent | One tombstone |
| Delete, put B | B | One value B |

Other transactions see only their own writes and versions visible at
their snapshot. Before the commit decision, prepare at most one entry
per `(key, txn_id)`.
An unexpected duplicate is an error. Never silently ignore an insertion
failure or publish a partial write set. Earlier transactions' versions
remain available until compaction.

## Compaction (Garbage Collection)

### When to compact

Compaction and reclamation answer different questions.

1. **Can the index forget this version?** Keep every version required by a
   registered snapshot, including a suspended scan, and the state needed
   by future readers. Keep a tombstone while removing it could expose an
   older value. Preserve the evidence needed for conflict checks, including
   deletes. Snapshot registration must be coordinated with compaction.
2. **Can the allocation be freed?** After unlinking, the collection waits
   for any outstanding protection of that storage to end. A reader may
   still be using a detached entry.

An active scan can have an older value cached in its cursor or saved as
the best candidate so far. Unlinking that value does not clear the cache.
Keep the winning tombstone discoverable until older values it hides are
gone from all sources **and** no scan can still surface such a value.
This includes suspended scans. For example, a higher start ID can put
an older commit ahead of its tombstone in traversal order. A scan that
cached that commit before cleanup must still return absence, just like
a fresh point lookup at the same snapshot.

V2 models a conservative rule that both adapters can use. Keep a winning
tombstone at position `p` while any registered cutoff exceeds `p` or an
older entry could resurface in the index. A cutoff equal to or below
`p` already excludes the delete. Keep conflict evidence separately so a
writer at such a cutoff still conflicts after the tombstone is gone.
Retain detached CLOG records until the registry is empty. Serialize these
decisions with registration.
All cursors and candidates that can still affect visibility must be covered
by a registration, including owned copies. Continuous reader overlap can
delay cleanup indefinitely. More selective rules need separate verification.

For example, suppose a reader sees commits through position 60. Key 5
has committed versions at positions 10, 50 and 100, with no other readers
or history requirements. The snapshot needs 50 and fresh readers need
100. Only 10 is eligible for removal. The existence of a newer version
alone cannot justify removing 50.

These positions describe commit order. The exact compaction predicate for
transaction IDs, in-flight transactions and snapshots remains subject to
[the ST-4 verification requirement](VERIFICATION.md).

## Integration with starfish-storage

### Where MVCC sits in the stack

```text
┌─────────────────────────────────────────────────────────────┐
│                      Transaction layer                      │
│  Private write set, begin, commit and abort                 │
├─────────────────────────────────────────────────────────────┤
│                      MvccEngine<I, C>                       │
│  Visibility, conflicts and compaction eligibility           │
│  C coordinates snapshots, decisions and publication         │
├─────────────────────────────────────────────────────────────┤
│                        MvccIndex<I>                         │
│  Composite bounds and grouping by user key                  │
├─────────────────────────────────────────────────────────────┤
│               I implements VersionIndex<K, V>               │
│  Ordered ranges, unique insert and exact delete             │
│  Pair<MvccKey<K>, Option<V>> in either skip list            │
├─────────────────────────────────────────────────────────────┤
│                    Buffer pool and pages                    │
│  Large values can be referenced by page ID                  │
├─────────────────────────────────────────────────────────────┤
│                             WAL                             │
│  Records writes and ordered decisions for recovery          │
└─────────────────────────────────────────────────────────────┘
```

### Transaction lifecycle

1. Allocate a transaction ID. Register a snapshot for the transaction
   under snapshot isolation, or for each statement under read committed.
2. Read through the private write set and the snapshot. Coalesce writes
   by user key. A read-only transaction can finish here after its last
   read. Release its snapshot without preparing versions or assigning a
   commit position. For writers, V2 ends private reads when preparation starts.
3. Freeze the write set. While the CLOG status is pending, log and install
   each final write. If installation fails, abort before any commit decision.
   An early conflict check can save work but cannot authorize a commit.
4. At the commit decision, apply **first-committer-wins** under snapshot
   isolation. Reject a writer if another transaction committed a value
   or tombstone for any key in its write set **at or after** the writer's
   exclusive snapshot cutoff. Serialize validation through publication
   for competing writers so they cannot both pass and then commit. On a
   conflict, abort and keep the installed entries invisible until cleanup
   can safely remove them.
5. Record the commit decision with its position, meet the [WAL policy](DESIGN.md)
   and publish in position order once all entries are available. A crash
   after the decision is durable but before publication must recover the
   transaction at that same position. Rebuild the committed prefix before
   admitting readers. The WAL protocol must ensure each recoverable
   decision has all its data and preceding decisions.
6. Release the snapshot when no reader needs it. Coordinate compaction
   with registration and release, including scans suspended on I/O.

Under snapshot isolation, suppose A starts at cutoff 8. An unrelated write
commits at position 8, then B starts at cutoff 9. Both write key 42. If A commits
first at position 9, B must abort because 9 is outside B's snapshot.
The same rule applies if A deleted key 42.

For **read committed**, the reference model allows two unconditional
writes to the same key to commit. The later commit position wins once
both are published. Such a write can overwrite a change made since an
earlier statement read the key. An update that depends on that read
must validate the expected version through commit and reject or retry
the operation on conflict. The mechanism remains open.

This describes the visibility requirements. The commit protocol still
needs verification. Serializable isolation would also need to address
read dependencies and predicates beyond same-key write conflicts.

### Cancellation during commit

Before the first installation or WAL submission, the transaction
coordinator takes responsibility for the frozen write set and the
transaction's outcome. Dropping the caller's future cancels its wait.
The coordinator keeps the work alive independently and routes local
index operations to the owning reactor.

- **Before a decision**, cancellation can win the race to abort. Prevent
  further preparation, settle outstanding attempts and make the abort
  visible to cleanup and flush. Reconcile every possible installation
  using the write set and transaction ID. An insert can unwind after
  linking a version, so the list of successful returns is insufficient.
  Remove only that transaction's aborted versions when safe. In V2 a lost
  installation reply leads to settlement, abort and reconciliation. The
  coordinator never dispatches the same installation twice, even if an
  attempt settled without linking.
- **While the decision is uncertain**, resolve the authoritative outcome
  before choosing cleanup or publication. An accepted WAL write can
  complete after cancellation. Keep its buffers and operation state alive
  through terminal completion. A participant cannot unilaterally abort a
  prepared transaction on loss of contact.
- **After an irrevocable commit**, the coordinator completes publication
  at the assigned position even if the original caller has gone away.
  Recovery takes over after a crash. A recorded decision alone cannot
  authorize a success reply. Wait for the required durability and publication.

Abort and commit must be mutually exclusive. The owner releases validation
and snapshot resources when their obligations end on either path. The
mechanism for retaining and recovering this state is a model obligation.

Cleanup can lose the result of `delete` before or after the logical mark.
Once further installations are ruled out, record a single intent per
eligible, present version before calling `delete`. Look up the exact
user key and writer ID again after an interruption.

- If the entry is present, keep its intent. Retry with that intent only
  after confirming the version is still eligible. A newly registered
  snapshot can protect a tombstone between attempts.
- If the entry is absent, consume its intent and count the removal in
  one step. Absence without an intent can mean an install never linked.

Both abort cleanup and compaction follow this rule. The model serializes
cleanup transitions.

### Retrying a transaction ID

The coordinator issues unique transaction IDs. A retry under the same ID
joins ongoing resolution or returns the terminal abort or commit, including
the original commit position. The same durability and publication requirements
apply to the original caller and to retries. A retry never starts a second
execution. Reject unknown IDs and requests that reuse an ID for different work.

In the V1 specification, bind the ID to the original request when the
coordinator accepts it. Compare the full ordered request, including its
transaction options, conditions, operation kinds, keys and values. A put
and a delete can have the same composite key. `MvccEntry` equality ignores
the payload and cannot establish request identity. Check the binding
before joining a retry or returning an outcome. A mismatch must leave
the original request and outcome unchanged.

The [planned V1 WAL recovery model](VERIFICATION.md#2-verification-artifacts)
will check a **retry floor** for each transaction ID space. The current V2
visibility model leaves retry expiry out of scope. IDs below the floor
are expired, even if a row still carries the ID. The floor advances
monotonically, independently of the snapshot cutoff. Serialize advancement
with admitting retries and keep it behind unresolved transactions and
active retries. The retention period is a policy choice.

Reserve IDs durably before exposing them, for example by reserving a
range at once. After a restart, skip unused IDs in the reserved range.
An ID issued before its first WAL write must never identify new work.
Before recycling the WAL, persist the allocator high-water mark, the
floor and enough information to resolve every unexpired ID, including
aborts and commits whose last version was compacted away. For each accepted
request retain its binding alongside its outcome, independently of any
rows or log segments about to be removed. The encoding remains open. Persist an
advance of the floor before discarding the corresponding outcomes.
Restore this state before accepting requests after a restart. Expiry
does not release CLOG status still needed by a version or reader.

V1 must specify how to resolve outstanding IDs after a crash, including
one with no prepare record or a persisted decision beyond a permanent
gap. Fence off the incomplete suffix before resuming publication. Reject
re-execution and withhold success while the outcome is uncertain. A
participant cannot infer an abort from a missing local record if a common
decision could already exist elsewhere.

## LSM Tree Integration

For large datasets backed by LSM trees, the flatten model maps naturally:

- **MemTable** uses the same composite key as the version index.
- **SSTable** entries sort by `(key, !txn_id)` on disk.
- **Compaction** preserves versions required by readers across all levels.
- **Bloom filters** use the user key `K`. A point lookup can skip tables
  that definitely lack the key. Merge matching groups across active and
  frozen MemTables and candidate SSTables before selecting a visible version.

```
Write path:
  Private writes → log and install final entries → publish commit

Flush:
  Frozen MemTable → staged file → installed SSTable after resolution

Compaction:
  Merge SSTables and remove only versions proven obsolete
  Keep tombstones needed to hide older entries in any level
```

### Flush and recovery

A flush can stage a frozen MemTable containing pending writes. Keep the
MemTable readable and retain its recovery log until the new table is
installed. For each writer represented in that buffer, wait for abort or
for its commit to be both durable and published. Omit aborted entries.
Install the resulting SSTable atomically with the metadata needed to
recover each transaction's commit position. Unresolved entries must never
enter an installed SSTable. A long-running writer can delay installation.
Only retire WAL records once all their effects are recoverable, including
any writes by the same transaction in other buffers.

After a crash, ignore uninstalled files. Recover the installed tables
and replay the remaining committed WAL records idempotently by composite
key. Restore CLOG status for every readable entry before opening the index.
If a pending value or tombstone was staged but never durably committed,
both point reads and scans must still return the previous committed value.

## Threading Model: Shared-Everything vs Thread-Per-Core

Two index implementations support the [three deployments](#one-mvcc-engine).
The cooperative index can use either local or shared coordination.

### Mode A: Shared-Everything (lock-free)

Several reactor threads access the same index. The lock-free property
applies to the skip list. The transaction protocol still needs coordination.

```
┌──────────────────────────────────────────────────────────────┐
│                    Shared MVCC index                         │
│  SkipList<Pair<MvccKey<K>, Option<V>>, DomainGuard>          │
│         (lock-free, CAS-based, epoch GC)                     │
│                                                              │
│   Thread 0 ──┐                                               │
│   Thread 1 ──┼──► concurrent insert / range / exact delete   │
│   Thread 2 ──┤                                               │
│   Thread N ──┘                                               │
└──────────────────────────────────────────────────────────────┘
```

The current `concurrent::SkipList` uses atomic links and CAS. For storage
on coordinator-managed reactors, the proposed shared version index is
`SkipList<Pair<MvccKey<K>, Option<V>>, DomainGuard>` with
`starfish_epoch::DomainGuard`.

Each version is immutable, so `Pair` can store the value inline. Use
`SortedCollection` consistently for insertion, removal and range scans.
The range returns a protected pair. On [resumption](#cursor-protection-and-suspension),
map the saved bounds to search pairs with `None` as the unused value.
`Pair` compares only its key.
The [general-purpose map example](../README.md#skiplist-index) uses
`MapEntry` for replaceable values. Its `get_ref` and `repin_key` helpers
are specific to that representation.

### Mode B: Thread-Per-Core (one index per shard)

One reactor owns each shard's index. Its local tasks can hold overlapping
reads and writes across I/O waits, but only one task edits links at a time.
Requests from other reactors arrive as messages. The diagram assumes the
proposed cooperative implementation.

```
┌────────────┐  ┌────────────┐  ┌────────────┐  ┌────────────┐
│   Core 0   │  │   Core 1   │  │   Core 2   │  │   Core N   │
│            │  │            │  │            │  │            │
│ Shard[0]   │  │ Shard[1]   │  │ Shard[2]   │  │ Shard[N]   │
│ SkipList   │  │ SkipList   │  │ SkipList   │  │ SkipList   │
│ WAL segment│  │ WAL segment│  │ WAL segment│  │ WAL segment│
│ Buffer Pool│  │ Buffer Pool│  │ Buffer Pool│  │ Buffer Pool│
│            │  │            │  │            │  │            │
│  (no CAS   │  │  (no CAS   │  │  (no CAS   │  │  (no CAS   │
│   needed)  │  │   needed)  │  │   needed)  │  │   needed)  │
└─────┬──────┘  └─────┬──────┘  └─────┬──────┘  └─────┬──────┘
      │               │               │               │
      └───────────────┴───────┬───────┴───────────────┘
                              │
                    message passing for
                    cross-shard transactions
```

The owner can update links without CAS. Other tasks on the same reactor
may still hold an older entry, so reclamation must respect their handles.
Compaction runs on the owner and respects all snapshots that can read
the shard. The diagram shows per-core WAL segments as one option. The
[WAL layout and group commit policy](DESIGN.md) remain open.

### Sharding strategy

Partition keys across cores:

```rust
fn shard_for_key<K: Hash>(key: &K, num_cores: usize) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish() as usize % num_cores
}
```

Or range-based sharding for range-scan-heavy workloads:

```rust
fn shard_for_key_range<K: Ord>(key: &K, boundaries: &[K]) -> usize {
    boundaries.partition_point(|b| b <= key)
}
```

### Cross-shard transactions

Local transactions can edit their index on the owning core. A transaction
spanning multiple shards also needs a common decision. A candidate is
two-phase commit over reactor messages. Each participant validates its
writes and prepares the pending versions. A reader must never observe
only part of the transaction, even if the decision reaches the shards at
different times. A cutoff can include a decision only once every affected
shard can serve it. A lagging participant must catch up or delay the read
before returning a result at that cutoff. Recovery and coordination with
publication remain open.

Snapshot registration must cover every shard a reader may visit before
compaction advances there. A shared `min_active_snapshot` could summarize
registered readers. Its correctness depends on the protocol for registering
a reader and observing that summary. An atomic load alone cannot establish
that a concurrent registration was included.

### Skip list variant for thread-per-core

The [three collection models](../../starfish-core/docs/cooperative-collections.md)
separate exclusive mutation, sharing on one reactor and access from
multiple threads. The proposed `cooperative::SkipList` targets Mode B.
Readers can keep entries across a suspension while another task writes.
A sequential index borrowed through `&mut self` requires conflicting
borrows to end before writing.

A shard can use the existing concurrent list today. Changing its guard
cannot remove the atomic instructions in the list. A no-op guard that
frees a node on unlink would invalidate a local reader's retained reference.

For MVCC, each final write adds a version or tombstone. Compaction asks
the collection to remove an old entry only when visibility rules permit
removal. A local result handle would keep the detached version readable
until the last reader releases it, even across I/O. The guard has no say
in which version a transaction may see.

### Hybrid: per-core indexes + shared metadata

One option is to share the transaction ID allocator, commit log and
snapshot registry while keeping index links local to each reactor.
The representation of this shared metadata, including any summary of
active snapshots, must satisfy [ST-3 and ST-4](VERIFICATION.md).

## Memory Considerations

### Key duplication

Each version duplicates the key bytes. Mitigation strategies:

1. **Intern keys**: For `Vec<u8>` keys, use `Arc<[u8]>` — versions share the
   key allocation via reference counting.
2. **Small keys**: For integer or fixed-size keys, duplication is negligible.
3. **Aggressive compaction**: Keep version count low per key.

### Skip list overhead

With a promotion probability of 0.5 and eight-byte links, the average tower
uses about 16 bytes for links. Ten million indexed versions would use
about 160 MB for links alone. Long-lived snapshots can limit how much
compaction can remove.

## References

- [crossbeam-skiplist-mvcc](https://github.com/al8n/crossbeam-skiplist-mvcc) — flatten and nested approaches
- [Erta: Exploring the Design Space of MVCC](https://www.vldb.org/pvldb/vol16/p1).
- [An Empirical Evaluation of In-Memory MVCC](https://db.in.tum.de/~muehlbau/papers/mvcc.pdf)
- [Hekaton: SQL Server's Memory-Optimized OLTP Engine](https://www.microsoft.com/en-us/research/publication/hekaton-sql-servers-memory-optimized-oltp-engine/)

## Issues

1. **Range coverage.** [VersionIndex](#versionindex) specifies how to
   translate group bounds. Verify both adapters preserve endpoints and
   required versions across concurrent writes and cursor resumption.
2. **Key ownership.** Assess borrowed bounds for point reads and exact
   deletion in [Mode A](#mode-a-shared-everything-lock-free). Supporting
   non-`Clone` keys in the engine would also require a way to preserve
   resume positions across cursor drops.
3. **Version order and commit order can differ.** Verify any shortcut
   against the reference lookup, including transactions that commit out
   of start order.
4. **Compaction and snapshot registration.** Define how the compactor
   observes a consistent set of snapshots, including readers suspended
   on I/O, and how it handles an empty set.
5. **Conflict detection.** Define how competing writers validate and
   publish without a race, including deletes and cross-shard decisions.
6. **Implementation caveat in current `skip_list.rs`: map `len()` can drift if APIs are mixed.**
   - For `SkipList<Pair<K, V>, G>`, `MapCollection::len` relies on `size`.
   - `size` is adjusted by map insert/remove paths, not by generic `SortedCollection` insert/delete paths.
   - If both APIs are used on the same instance, observed map length can be inaccurate.
