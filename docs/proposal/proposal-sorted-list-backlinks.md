# Lock-Free Sorted List with Safe Backlinks (`DEL_NEXT` Protocol)

**Status:** NOT IMPLEMENTED
**Crate:** starfish-core (proposed alternative to `SortedList`)
**Key files:** `starfish-core/src/data_structures/sorted/sorted_list.rs`, `starfish-core/src/data_structures/internal/marked_ptr_3bit.rs`

> Promoted from the uncompiled design sketch formerly stored at
> `starfish-core/src/data_structures/sorted/sorted_list_backlinks_protocol.rs`.
> Current `SortedList` uses 2-bit marks (`DELETE` / `UPDATE`) with identity-based
> unlink recovery from a live `start_node` or `HEAD`, not backlinks.

## Motivation

In lock-free linked lists using epoch-based memory reclamation:

- Forward traversal is safe because every followed `next` edge is read while the
  thread holds an epoch pin.
- Backward traversal via naive `prev` pointers is **unsafe** without an
  additional protocol, because a predecessor could already have been unlinked
  and reclaimed before the current thread pinned.

This proposal explores an alternative deletion and recovery protocol
(`DEL_NEXT`) inspired by Fomitchev–Ruppert backlinks, aimed at local backward
predecessor recovery instead of restarting scans from `HEAD` or a bucket
sentinel.

## Solution: `DEL_NEXT` Protocol

Use three mark bits in the `next` pointer (matching the prototype
`MarkedPtr3Bit` in `starfish-core/src/data_structures/internal/marked_ptr_3bit.rs`,
which requires at least 8-byte node alignment):

```text
Bit 0: DELETE   - Node is logically deleted
Bit 1: UPDATE   - Node superseded by a new version (follow next)
Bit 2: DEL_NEXT - "I am about to delete my successor"
```

The core idea is that `DEL_NEXT` serializes ownership of the `(pred, curr)` edge
before `curr` is marked `DELETE`, creating a happens-before relationship intended
to keep the predecessor link valid when following a backlink.

## `DELETE` Protocol (4 Steps)

To delete `curr` with predecessor `pred`:

```text
Initial: pred -> curr -> succ

Step 1: Claim ownership (blocks inserts between pred and curr)
    CAS pred.next: curr -> curr|DEL_NEXT

Step 2: Set backlink (safe - we own the (pred, curr) edge)
    Store curr.prev = pred

Step 3: Mark as deleted
    CAS curr.next: succ -> succ|DELETE

Step 4: Unlink
    CAS pred.next: curr|DEL_NEXT -> succ
```

### Intended Safety Argument (Sketch)

When a thread observes `DELETE` on `curr.next`:

1. Step 2 happened-before Step 3 (or was published by the helping path before
   Step 3).
2. Therefore `curr.prev` points to `pred`.
3. `pred` had `DEL_NEXT` set before `DELETE` was set on `curr`.
4. Under the epoch contract (subject to the multi-hop reclamation caveat in
   [Open Design Questions](#open-design-questions)), `pred` remains valid to
   inspect for recovery.

## Helping Protocol

A helper keeps its epoch pin and passes the tagged edge it loaded from
`pred.next`. That one load identifies both the deletion claim and its successor.
After helping or losing an unlink CAS, the caller reloads the edge.

```text
help_delete(pred, claimed_edge):
    require claimed_edge.marks == DEL_NEXT
    curr = claimed_edge.as_ptr()
    // Help Step 3
    loop:
        if curr.next has DELETE: break
        if curr.next has UPDATE: return  // Do not interfere
        CAS curr.next: X -> X|DELETE

    // Help Step 4
    CAS pred.next: claimed_edge -> curr.next.as_ptr()
```

## Insert Protocol

```text
insert(key):
    new_node = allocate(key)
    loop:
        (pred, curr) = find(key)
        edge = load(pred.next)
        if edge.marks == DEL_NEXT:
            help_delete(pred, edge)
            continue
        if edge.marks != 0 or edge.as_ptr() != curr:
            continue  // Re-find the insertion point
        if curr != null and curr.key == key: return false

        new_node.next = curr
        if CAS pred.next: edge -> new_node:
            return true
```

## Traversal with Snipping

```text
traverse(key):
    pred = head

    loop:
        edge = load(pred.next)
        if edge.marks == DEL_NEXT:
            help_delete(pred, edge)
            continue
        if edge.marks != 0:
            pred = head  // Recover from a live anchor
            continue
        curr = edge.as_ptr()
        if curr is null: return (pred, curr)

        // Snip DELETE/UPDATE marked nodes
        next = load(curr.next)
        if next has DELETE or UPDATE:
            CAS pred.next: edge -> next.as_ptr()
            continue

        if curr.key >= key: return (pred, curr)
        pred = curr
```

## Backlink Recovery

When a predecessor is deleted during an operation:

```text
find_valid_pred(node):
    curr = node
    loop:
        if curr is sentinel: return curr
        if curr.next has no DELETE/UPDATE: return curr
        curr = curr.prev  // Follow backlink
```

## Concurrent Scenarios

### Insertion replaces a cached successor

A traversal remembers `A -> C`. Another thread inserts `B` between them and
a deleter claims `A.next == B|DEL_NEXT`. The traversal's next load from
`A.next` identifies `B` as the node to help delete. Passing the cached `C`
would mark a different key before the unlink CAS detected the mismatch.
Insertion uses the same single-load rule and repeats its search if the unmarked
edge has changed. This interleaving should be included in the protocol model.

### Adjacent Deletions

```text
Initial: A -> B -> C -> D
T1 deletes B, T2 deletes C

T1: CAS A.next: B -> B|DEL_NEXT           (ok)
T2: CAS B.next: C -> C|DEL_NEXT           (fails if B is already marked)
T2: helps T1 complete
T2: retries from A, deletes C
```

### Predecessor Deleted

```text
Initial: A -> B -> C -> D
T1 deletes C (pred=B), T2 deletes B

T1: CAS B.next: C -> C|DEL_NEXT           (ok)
T1: Store C.prev = B
T1: CAS C.next: D -> D|DELETE             (ok)
T2: deletes B, unlinks it: A -> C
T1: CAS B.next: C|DEL_NEXT -> D           (fails: B has DELETE)
T1: uses backlink: C.prev = B, B.prev = A
T1: finds A is valid, pred = A
T1: CAS A.next: C -> C|DEL_NEXT           (ok)
T1: CAS A.next: C|DEL_NEXT -> D           (ok)
```

## Target Invariants

1. **`DEL_NEXT` ownership:** At most one active deletion claims `DEL_NEXT` on a
   given `pred.next` edge at a time.
2. **Backlink validity:** Observing `DELETE` on `curr.next` implies `curr.prev`
   is initialized and safe to dereference within the active epoch.
3. **No lost nodes:** A node is retired only after physical unlinking.
4. **Progress:** Cooperative helping ensures blocked threads make progress.
5. **Linearizability:** Insert linearizes at its publishing CAS, delete at the
   `DELETE` mark, and find at reading the node key/mark.

## Comparison with Current `SortedList`

| Dimension | Current `SortedList` | `DEL_NEXT` Backlinks Proposal |
|---|---|---|
| Mark bits | 2 bits (`DELETE`, `UPDATE`) | 3 bits (`DELETE`, `UPDATE`, `DEL_NEXT` via `MarkedPtr3Bit`) |
| Per-node overhead | `next` pointer only | `next` + `prev` backlink pointer |
| Delete CAS count (uncontended) | 2 (`mark DELETE` + `unlink`) | 3 CAS + 1 store (`DEL_NEXT`, `prev`, `DELETE`, `unlink`) |
| Unlink recovery | Identity scan from live `start_node` (e.g., bucket sentinel) or `HEAD` | Backward walk via `prev` chain to nearest unmarked node |

## Open Design Questions

Before implementing or formally modeling this protocol, four subtle concurrency
cases in the sketch above must be resolved:

1. **Helper vs. Step 2 race:** If the deleting thread pauses between Step 1
   (`pred.next = curr|DEL_NEXT`) and Step 2 (`curr.prev = pred`), a helper in
   `help_delete` can execute Step 3 (`curr.next |= DELETE`) before `curr.prev`
   is written. Helpers must therefore publish `curr.prev = pred` (with
   Release/Acquire ordering) *before* attempting Step 3.
2. **Combined `DEL_NEXT | DELETE` state:** In the "Predecessor Deleted"
   scenario, `T2` deletes `B` while `B.next` already carries `DEL_NEXT`. The
   protocol must specify whether deleting `B` helps clear `B`'s `DEL_NEXT` first
   or allows `B.next` to carry `DEL_NEXT | DELETE` simultaneously, and how
   helpers handle that combined state.
3. **Multi-hop backlink reclamation under EBR:** Epoch protection guarantees
   that nodes reachable *after* pinning are not freed, but a chain `C -> B -> A`
   can point backward to a node `B` that was already unlinked and retired
   *before* the current thread pinned (while `C` remained linked until after the
   pin). Safe EBR backlinks require either ensuring `B` cannot be reclaimed
   while any reachable node still stores `prev == B`, or falling back to a live
   forward anchor (like `HEAD` / bucket sentinel).
4. **`UPDATE` interaction:** `help_delete` bails out when `curr.next` has
   `UPDATE`, which would leave `DEL_NEXT` set on `pred.next` unless `DEL_NEXT`
   is cleared or resolved alongside the replacement chain.
