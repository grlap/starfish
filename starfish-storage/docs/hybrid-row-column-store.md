# Hybrid row and column storage

**Status:** NOT IMPLEMENTED
**Crate:** starfish-storage
**Key files:** docs/mvcc-skiplist.md, docs/DESIGN.md

Design proposal for one logical table serving point updates and long analytical scans. A client that reads an order after its update commits should see the new amount. A report that started before the commit should finish with the old amount, even if it reaches that order later. Both paths use the same transaction status and visibility rules.

## Physical layout

| Component | Contents | Access pattern |
|---|---|---|
| Row store | Versioned rows addressable by a stable row ID or primary key | Point reads and transactional updates |
| Index base | Immutable rows for one generation of a primary or secondary index. A columnar subtable also carries per-column bounds. | Point lookups or projected scans, according to the index |
| Table delta | One commit-ordered stream per table. Each entry identifies a committed transaction and references its immutable batch of row changes. | Replay the same history into primary and secondary indexes |

Parquet is one possible format for an immutable columnar base. A batch of changes can span several linked pages, for example 10,000 changes per page. The writer makes those pages durable during preparation. A single record in the table stream publishes the complete batch. Page size and object placement can change independently of the commit protocol.

## Preparing changes and publishing a commit

The first implementation scopes commit order to one table. A writer receives a stable `txid` when it starts. It prepares immutable row versions and a batch of references to them. Each change carries a stable `row_id`:

| Operation | `before_ref` | `after_ref` |
|---|---|---|
| Insert | Empty | New version |
| Update | Previous version | New version |
| Delete | Previous version | Empty |

A transaction can coalesce several edits to the same row into its original and final references. All referenced versions and batch pages must be durable before publication. They can live in object storage while their commit status is pending.

In one serializable distributed KV transaction, the writer:

1. Checks whether this `txid` already committed and returns the recorded result on retry. Otherwise it validates the write preconditions, including ownership of any required leases.
2. Reads `table.head` and assigns the next table-local commit position. Concurrent publishers serialize on this key.
3. Writes the stream entry at that position, associates the row-store versions with the same commit decision, and advances `table.head`. A decision can publish a prepared multi-page write set through one reference.

A client receives success after that KV transaction commits. A crash before publication leaves prepared changes invisible. After a lost acknowledgement, the recorded decision lets the writer recover its original commit position. Aborted work consumes no position. Recovery may reclaim unpublished objects once their transaction can no longer publish them.

For example, T102 starts first and stages block X. T103 stages block Y and commits at position 501. A reader at 501 sees Y and can finish scanning while T102 remains open. If T102 commits later, its block X enters the stream at 502. Compaction through 501 is already safe.

Row lookups and scans use the [MVCC visibility rule](mvcc-skiplist.md#point-reads-and-visibility).
Here `read_at` names the last included commit. The MVCC cutoff is the
exclusive boundary immediately after it. For example, `read_at = 501`
corresponds to cutoff 502. Both paths include Y and exclude X. Select
the greatest committed position strictly below the cutoff, then apply
the tombstone rule. An implementation can store commit positions in the
row index or resolve them through commit metadata. Start IDs alone cannot
determine the winner.

## Page publication and leases

In the page-based variant, a writer takes an exclusive lease on a logical page before copying its current version. The lease serializes writers even when they update different rows on that page. Storage such as S3 can hold the copy under a fresh key. The commit transaction validates the specific, still-valid leases for all affected pages and publishes their version links under the same decision as the delta. A paused writer that loses its lease cannot publish its stale copy.

## Snapshots and index generations

| Scope | Descriptor | Meaning |
|---|---|---|
| Table | `head`, `commit_stream` | Highest published commit position and the history shared by all indexes |
| Index generation | `epoch`, `base_ref`, `built_through` | Immutable base containing all effects through the inclusive commit position `built_through` |
| Scan | Pinned generation, `read_at` | Table head captured at snapshot opening, or a previously pinned position for a repeatable read |

Choose a generation with `built_through <= read_at` and retain it and its required history for the scan. All workers use the same `read_at`. The result is the base plus commits in **`(built_through, read_at]`**, applied in commit order. If both positions equal 507, the base already answers the scan. A physical page and offset can speed up seeking to the first replay record. The commit positions define which records belong to the result.

## Compaction and online index build

To rebuild an index, pin an existing base and the stream through a chosen target position. Fold the interval into new immutable base objects and record the target as `built_through`. A threshold such as 10,000 new changes can trigger the build. Writers keep publishing to the table stream throughout. For example, epoch 1002 can finish at 505 while the table reaches 510. Atomically switch the index's active descriptor from epoch 1001 to 1002 once the base is durable and its replay interval is available. A reader at 510 replays commits 506 through 510 on that base.

For a first secondary-index build, pin a consistent primary-index view at the target and construct the new base in secondary-key order. The same table stream supplies subsequent changes. If order 42 moves from customer A to B, the builder reads the old and new versions via `before_ref` and `after_ref`, removes `(A, 42)`, and adds `(B, 42)` as effects of one commit. Writers can produce these references before the secondary index exists.

Retention follows consumers. Keep base objects, stream entries, and their referenced row versions while a serving generation, pinned reader, or builder still needs them. A long-running read pins history. A long-running writer may hold leases on conflicting data, while unrelated commits can continue to advance the compaction boundary.

A shared `table.head` gives each single-table scan a scalar snapshot. It also creates a potential write bottleneck even for disjoint rows. Measure commit throughput, retries, and tail latency for short transactions on one hot table before changing the sequencing scheme. Cross-table snapshot coordination is a separate design decision.

## Replay invariant and implementation check

At a fixed `read_at`, every retained compatible generation with complete replay history must produce the same logical rows. For an implementation check, start with order 42 under customer A at position 500. Move it to customer B at 501, update its amount to 120 at 502, and advance to 507 with independent commits. Build replacement generations through 501 and 505 while reads continue. Compare the row-store view and the index results at 507 before, during, and after cutover. Every result must contain order 42 once under B with amount 120 and exclude the old key under A. A read pinned at 500 must still return the original value under A.

## Bounds, filtering and aggregation

For each column, the static base has fixed bounds. Delta bounds expand as values are appended and must cover new values before those values become visible. A rollback may leave a wider range. Given bounds for both nonempty parts, their union covers the subtable:

```text
lower = min(static_min, delta_min)
upper = max(static_max, delta_max)
```

If one part is empty, use the other part's bounds. If a relevant bound is unknown, it cannot justify pruning. Bounds attached to a pinned generation must cover every value visible to its reader. Within a subtable that survives pruning, first determine the visible logical row, then evaluate the filter and aggregate exactly once.

For example, order 42 has amount 100 in the base and a visible replacement of 120 in the delta. A sum includes 120 once. If an update instead moves the order from May to June, a May scan must suppress the old row, and a June scan must find the replacement. The after-image supplies the unchanged amount via its version reference. Delta bounds alone cannot tell a scan which base rows have been superseded.

## Merging a base scan with the delta

For an unordered full scan, expose an iterator that yields one visible row at a time. While visiting the base, use a bitmap with one bit per position in that generation. A clear bit allows the iterator to pass the base row through. A set bit directs it to an in-memory hash map from row ID to delta versions. Resolve those versions in commit order within the scan's replay interval. Return the base row if no change is visible, return the updated row if replaced, or skip the position and continue on a visible delete.

After the base is exhausted, emit each visible row inserted since the base exactly once, taking later updates and deletes into account. For base rows A, B, C and visible changes updating A, deleting B, and inserting D, successive calls return A′, C, D, then end. Ordered index scans must merge by index key to preserve ordering.

Treat the bitmap and hash map as derived scan accelerators. A zero bit is usable only when the map and bitmap cover all relevant visible changes for the pinned generation. During rebuild or recovery a scan can fall back to replaying the shared stream until that coverage is established. A bit set speculatively before commit may survive rollback and cause an extra lookup. The physical mapping from row IDs to base positions and the choice of a row or batch interface remain implementation decisions.
