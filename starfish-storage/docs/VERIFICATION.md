# starfish-storage — Verification

**Status:** IN PROGRESS — bounded V2 checks and ordered index contract tests
**Crate:** starfish-storage
**Key files:** `tests/mvcc_v2/main.rs`, `tests/mvcc_v2/history.rs`, `tests/mvcc_v2/index.rs`, `tests/mvcc_v2/protocol.rs`, `tests/version_index/main.rs`, `tests/version_index/contract.rs`, `tests/version_index/fixtures.rs`, `tests/version_index/list.rs`, `tests/version_index/domain.rs`, `tests/version_index/supervisor.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md).
> Model → check → implement → conformance-test. No storage protocol gets implemented before
> its model is checked. Dominant failure classes: **durability loss, recovery divergence,
> isolation anomalies** — all protocol-level, all nearly untestable after the fact.

## 1. Properties (to be refined alongside the models)

- **ST-1 — Recovery soundness (WAL).** At any crash point, including a torn
  log tail, recover the complete durable prefix in the same commit order
  used for publication. Each durable decision retains its original position
  and all its writes, even if it had yet to become visible. Exclude pending
  and aborted writes. Repeated crashes during recovery must be idempotent.
- **ST-2 — Commit durability.** A durable acknowledgement requires the
  complete recoverable prefix through that transaction, including the data
  for each decision. An original request and a same-ID retry must also wait
  for publication before returning success. Any weaker `WalSyncPolicy`
  must specify its loss window separately.
- **ST-3 — MVCC visibility.** Point reads and scans must agree with the
  [reference lookup](mvcc-skiplist.md#point-reads-and-visibility). For each
  key, select the greatest committed position below the snapshot's exclusive
  cutoff. The reader's last private write takes precedence. A winning
  tombstone suppresses the key. Under snapshot isolation, reject a writer
  if another transaction committed a value or tombstone for any key in
  its write set at or after the writer's cutoff. Validation must remain
  effective through publication.
- **ST-4 — GC safety.** Compaction must preserve the results of registered
  snapshots and future reads, including when removing a tombstone could
  expose an older value cached by a cursor or held as a scan candidate.
  Keep CLOG status available while a version,
  cursor or retained handle can still need it. Verify any snapshot
  watermark against concurrent registration, suspension and release.
- **ST-5 — Buffer pool write-ahead invariant.** A dirty page is never written before the WAL
  records covering its changes are durable (LSN ≤ flushed-LSN discipline); pinned pages are
  never evicted.
- **ST-6 — Checksum totality.** Corrupt pages and WAL records are detected, never
  interpreted.

## 2. Verification artifacts

- **V1 — WAL recovery model (ST-1, ST-2), before any WAL code.** Stateright model: log as a
  sequence with crash-at-any-prefix + torn-tail nondeterminism; check ST-1 exhaustively for
  small histories. Share a **read committed** trace with V2 where two
  unconditional writes to one key have positions 8 and 9, but 9 is ready
  to publish first.
  Crash between durable decision and publication. Check that recovery
  preserves the positions and result for each durable prefix. Also persist
  record 9 alone and crash with a permanent gap at 8. V1 must resolve the
  excluded suffix and test a retry of the original ID before and after
  another restart. Neither a fresh execution nor a commit reply based on
  the isolated record is valid. Stage a
  MemTable with a pending value or tombstone and crash before its durable
  decision. Also crash after the decision on either side of SSTable
  installation. Require a recoverable CLOG status for every readable entry.
  Drop a commit waiter with WAL I/O outstanding. Check both possible
  decisions against the durable log, including a retry with the same ID.
  Compact away the last version, checkpoint, recycle its WAL and restart.
  Retry on both sides of the [retry floor](mvcc-skiplist.md#retrying-a-transaction-id).
  For an unexpired ID, first retry with a changed value, then replace a
  put with a delete on the same key. Reject both without reporting the
  original result or changing any row. Retry the original request and
  recover the same commit position or abort. Reject expired IDs. Keep
  this history for V3 recovery replay. Crash on either side of advancing
  the floor. No retry executes the writes again and no restart reissues
  an old ID.
  Escalate to Quint/Apalache if the state space demands it. The model's
  transition vocabulary becomes the implementation's module API.
- **V2 — [MVCC visibility model](#3-running-the-v2-model) (ST-3, ST-4), before MVCC code.** Model the
  ordered map of `(key, version)`, private writes, CLOG, snapshots and GC.
  Compare point and range reads before and after a pending value or
  tombstone commits or aborts. Include out-of-order commits, repeated writes
  (put–put, put–delete, delete–put) and a suspended scan during compaction.
  Start two writers at cutoffs 8 and 9. Before either writes A, check
  that only the second sees B committed at position 8. Keep these expected
  reads in the replay history so they are independent of the captured
  cutoffs. If one writer commits A at position 9, the other must abort.
  Also cache a pending entry in a cursor, abort the writer,
  unlink the entry, then resolve its status and read the prior committed
  value. In a separate trace, cache a committed value that sorts ahead
  of its winning tombstone. Unlink the value and attempt to compact the
  tombstone before the scan resumes. Both scan and point read must report
  absence. In V1's flush cases, compare point reads and scans against the
  durable prefix. An uncommitted staged entry must leave the prior value
  visible. Replay the V1 publication trace under read committed and check that no
  snapshot contains position 9 without 8. Compare live and recovered
  reads at the same cutoff. Include these histories.
  - Drop the caller during preparation, during an uncertain decision
    and after an irrevocable commit. Cancel while two installations are
    outstanding. Let one link after cancellation or settle without linking.
    Allow an insert to unwind after it links a version. Check that the
    coordinator resolves a single outcome,
    reconciles all possible entries and lets a waiting flush progress
    once outstanding work and decisions have settled.
  - Interrupt abort cleanup and compaction on either side of the logical
    mark. Before the mark, the exact version must still be present. After
    the mark, a fresh lookup must miss it and a protected result must
    remain usable. Retry cleanup and count each removal once. Allow
    physical unlinking to finish later.
  - Write one key on each of two shards in **one transaction**. Stagger
    preparation, decision delivery and local application. Read both shards in either order
    with one registered cutoff, suspending between visits. Check old,
    new and aborted outcomes. No completed read can see just one change.
  - Prepare writes to A and B under snapshot isolation. Let a second
    transaction commit only B at the first writer's cutoff. The first
    writer's commit must abort both entries. Live and recovered reads
    must return the original A and the second writer's B. Repeating
    cleanup must account for exactly two removals.
- **V3 — Conformance harness.** Replay V1 histories against WAL and recovery
  and V2 histories through the [generic engine](mvcc-skiplist.md#one-mvcc-engine)
  with each adapter. Retain every model counterexample as a regression.
  Include seeded, randomly generated histories for both protocols and
  preserve the seed and trace on failure.
  - Compare recovered records, decision order, acknowledged writes and
    same-ID retry outcomes with the V1 oracle across repeated recovery.
    Include a different request under the original ID after WAL recycling.
  - Compare each MVCC run against an independent model, for example a
    `BTreeMap` of versions with commit-order replay. A bug in shared
    visibility code can otherwise make both adapters agree.
  - Check duplicate insertion, exact removal from fresh lookups, open and
    closed composite bounds, empty ranges and retained results after cursor
    drop. Replace a composite key while a cursor is open and require
    strictly increasing results. Force one-version batches within a
    group and across tombstones.
  - For fixed and generated histories, compare point reads, ordered rows, winning
    versions, conflict outcomes and results after compaction. Include a
    suspended scan with a deleted resume key and an invisible tombstone.
  - Finish a read-only snapshot transaction and verify that it releases
    its snapshot without publishing a write. In one read-committed
    transaction, read A = 10, let another writer publish A = 11, then
    require the next statement to read A = 11.
  - Start with A = 10, B = 20 and C = 30. In a snapshot transaction,
    delete C privately. Pause a scan after returning A, before fetching B
    or C. Let another transaction commit B = 22. Resume with the original
    snapshot and private writes. The remaining output must be B = 20
    alone. A fresh reader outside the transaction must see A = 10,
    B = 22 and C = 30.
  - Run local tasks on one reactor and concurrent readers on participating
    reactors. Replay the cancellation histories. For hybrid use, replay
    the two-shard transaction with a common snapshot and delayed delivery.
    Also replay the case where both shards apply before persistence.
    Require both changes or neither. Keep coordination and reclamation
    checks specific to each deployment.
- **V4 — Crash-injection testing (ST-1, ST-5).** Simulated storage backend with torn writes,
  reordering, and power-cut at every step; ideally as part of the reactor's deterministic
  simulation mode (root doc, rung 9).
- **V5 — Elle-style isolation checking (ST-3).** Generated transaction histories checked for
  anomalies against the claimed isolation level, once transactions exist.
- **V6 — Creusot (ST-3, ST-6; optional research rung).** The crate is `unsafe`-free by policy
  precisely to keep deductive verification of pure functions (visibility predicate, checksum
  framing, page arithmetic) on the table.

Gate: no WAL/MVCC/buffer-pool implementation PR without its model landed and green first
(V1/V2); recovery-path changes rerun V3/V4.

## 3. Running the V2 model

Run both commands before merging changes to the visibility rules or model.
Any failing history blocks the change.

```sh
cargo test -p starfish-storage --test mvcc_v2
cargo test --release -p starfish-storage --test mvcc_v2
```

The [test cases](../tests/mvcc_v2/main.rs) use a finite Rust model. The
[history module](../tests/mvcc_v2/history.rs) defines replayable steps and
an independent oracle. It applies original writes in commit order, then
the reader's private writes, keeping the winning writer's ID even for
equal values. The [index](../tests/mvcc_v2/index.rs) instead traverses
composite keys in descending transaction-ID order within each user key.
It checks CLOG status and resumes after each examined version. An `Rc`
protects a prefetched entry. Once examined, the current winner is copied
by value and the scan releases that handle. Point reads and scans must match the
oracle after each step for current and registered cutoffs.

The [coordinator](../tests/mvcc_v2/protocol.rs) models atomic registration,
serialized validation and a contiguous published prefix. Each shard starts
with a distinct old row in the two-shard test. `Deliver` records receipt.
`Apply` requires the exact prepared version to be present before updating
that participant's local CLOG view. After each step, V2 checks that every
version linked by `Install` or `Link` remains indexed by key and writer ID
until publication or a settled abort. This includes links whose replies
were lost. A decision becomes visible once it has persisted, all its
participants have applied it and every earlier decision is visible.
Before each cutoff increment, V2 checks every written key against the
original transaction's final write, including the writer ID and payload
or tombstone. Each participant's CLOG must show the exact commit position.
These checks run for each decision that becomes publishable in the same step.
The tests enumerate all order-preserving merges of the following fixed
input sequences.

| Scenario | Inputs | Histories |
| --- | --- | ---: |
| Two read-committed writers on one key | Two sequences of decision, persistence and combined delivery/application, one registration and release, one compaction. Three value and tombstone combinations | 15,120 |
| One transaction on two shards | Two preparation orders and two visit orders. Six interleavings preserve delivery before application on each shard, plus one abort path. The reader can pause between shards | 17,440 |
| Cancellation after submission | The caller leaves at every boundary around commit, durability and delivery or abort | 6 |
| Read-only snapshot and one writer | A final read and read-only finish, a decision followed by persistence and combined delivery/application, and one compaction | 60 |

Fixed cases also cover repeated private writes, conflicting snapshots at
cutoffs 8 and 9, cancellation before submission, a lost insert or delete
reply, and compaction with a pending entry or a committed candidate held
across suspension. On failure, retain the printed `V2 history` as a regression.
Replay the same steps with each future adapter in V3.

One compaction history keeps three versions of A visible at once. A
transaction pins cutoff 8, a separate reader pins cutoff 9 and the
current cutoff is 10. Compaction must preserve writers 0, 2 and 3
respectively. Closing the reader makes only writer 2's version removable.
Releasing the transaction then leaves only writer 3's version.

Three negative controls use `ForceMark` to bypass removal eligibility.
One removes the only version visible to a registered reader. Two remove
a tombstone for an initially absent key, once just after submission and
once after local application while persistence is pending. Reads still
report absence in both tombstone cases, so V2 checks that the exact
entry remains in the index until publication.

A fourth control injects a missing tombstone directly before persistence
of the first decision unblocks two decisions. The missing entry belongs
to the second key of the second decision. Checking only the first decision
or waiting until after publication would miss the loss.

Four controls corrupt the first of two decisions published together.
Two change the stored row's user key or writer ID while leaving its
index key intact. Lookup still succeeds, so the identity check must fail
before the cutoff advances. The other two replace a tombstone with a
value or change the participant's commit position. Checking only the
final winner would miss those two faults.
All four controls check that the cutoff is unchanged when publication
fails and that the failure names the expected invariant.

Three phase checks reject a read-only finish after installation, after
abort or after a previous finish. Each must fail on the transaction phase
even if a private write would also disqualify the transaction.

The remaining controls advance a cutoff past a gap, repeat an in-flight
dispatch, retry after losing the reply or finish a transaction with a
private tombstone as read-only. Each control must trip its specific assertion.

V2 never dispatches an installation twice.
The first lost reply stops dispatch even if the caller is still waiting.
The coordinator waits for all outstanding attempts, including a late
link, before reporting the abort and allowing the flush. Cleanup checks
every attempted key, even if one never linked. Allowing another attempt would require
an explicit transition and a positive replay case. Duplicate insertion at
the index boundary has [separate tests](#4-ordered-version-index-contract).

### Bounds and assumptions

Each history has at most two keys, one per shard, five transactions including
setup, one explicit snapshot reader and at most three snapshot writers
with at most two competing writers per key.
Positions start at 7. There are at most three commit decisions. The scheduler
exhausts the listed merges only. It does not explore arbitrary transactions
or thread schedules. A scan may retain a candidate per key. The model keeps
the latest write position per key for conflict checks even after removing a
tombstone. It assumes a single readable index and atomic registration with
respect to compaction. Private reads are allowed only during `Editing`.
Preparation freezes the writes and installs pending entries. The commit
decision validates conflicts after installation.

`FinishReadOnly` completes an editing transaction with no writes. It
releases the snapshot without allocating a commit position or installing
a version. Fixed `ExpectRead` results check that after A changes from 7
to 8, the snapshot reader still sees 7 and the next read-committed
statement sees 8. Once the snapshot reader finishes, compaction removes
the old version even while the read-committed transaction remains open.
Each reader becomes flush-ready on its own `FinishReadOnly` step.
It needs no persistence or participant application. The 60 merges check
flush and reply eligibility after each step, independently of writer progress.
After both readers finish, the next writer must publish at position 9
with no gap. Both its reply and flush must be ready.
In the 60 merges, compaction can remove the old row only once the
snapshot has closed and the writer has published. A final compaction
checks that the old row was removed exactly once.

The model covers full scans with one-version batches. V2 checks private
writes on fresh scans only. Suspended scans in V2 use a snapshot without
private writes. V3 must combine both cases as described above and check
range end bounds and resumption past a resolved group, including one
whose winner is a tombstone.

Compaction uses [snapshot registration](mvcc-skiplist.md#when-to-compact)
to protect both prefetched entries and owned copies. A winning tombstone
stays while a registered snapshot can see the delete or an older version
remains indexed. Detached status records stay until all snapshots close.
This can defer reclamation under continuous reader overlap.

Cleanup records an intent for each eligible version before deletion.
`InterruptBeforeMark` leaves the version indexed. `InterruptDelete`
marks it before accounting. A cleanup pass consumes only intents for
versions confirmed absent by user key and writer ID. One history interrupts
two aborted writers on the same key at different stages. Cleaning up the
marked entry must preserve the other writer's intent. Another history
opens a snapshot after recording an intent for a tombstone. Compaction
must defer the mark until the snapshot closes, then reuse the intent.
Repeating either cleanup must leave the count unchanged.
This covers interruptions within a running process. Persisting cleanup
state across a crash is outside V2.

At the V1 boundary, `Persist` means the record for one decision and its
writes reached storage. Only the contiguous persisted prefix is recoverable.
The model rebuilds a fresh index up to the first gap. It checks live and
recovered cutoffs both when record 9 persists before 8 and when a participant
applies a decision before it persists. Even if decision 9 has persisted and
applied, flush and acknowledgement wait for both events at position 8,
in either order. In a two-shard trace, both shards apply before persistence.
The reader then opens a snapshot, reads A = 10 and pauses across `Persist`.
That step alone publishes both writes and allows flush and acknowledgement.
The reader resumes at its original cutoff and reads B = 20. A new reader
sees (11, 21). This models a strict durability policy.
V2 checks the recovered rows. V1 owns resolution of the original IDs after
a permanent gap.

`Dispatch` sends an installation and `Link` makes its version discoverable.
`SettleWithReply` confirms successful installation. `SettleWithoutReply`
means the attempt has ended but may or may not have linked. The first
missing reply or cancellation during preparation blocks further dispatch.
A later successful reply cannot reverse an abort. Cleanup and flush eligibility wait for
all attempts to settle, including attempts whose insert result was lost.
The model checks when a flush **can** proceed and assumes progress of
submitted work. It uses one ordered container partitioned by key with
independent participant status. It does not model network transport.

WAL encoding, torn writes, transaction ID reservation and retry expiry,
participant crash recovery, source handoff, and physical memory reclamation
remain outside these checks. V1, crash injection and real adapter replay
are still required for their respective implementations.

## 4. Ordered version index contract

Run both commands before merging changes to the interface or adapters.

```sh
cargo test -p starfish-storage --test version_index --test version_index_domain
cargo test --release -p starfish-storage --test version_index --test version_index_domain
```

Two binaries run the [shared checks](../tests/version_index/contract.rs)
on three fixtures. [`version_index`](../tests/version_index/main.rs) uses
a [local vector](../tests/version_index/fixtures.rs) and a
[`SkipList`](../tests/version_index/list.rs) with `DeferredGuard`.
The local cursor retains the previous entry in an `Rc` and searches the
vector again on each step, releasing the borrow between calls.
[`version_index_domain`](../tests/version_index/domain.rs) runs the
same skip list adapter with `DomainGuard`. Only this binary links
`starfish-epoch`, whose global allocator uses MiMalloc. Keep it separate
so the other tests retain the system allocator. System allocator
poisoning and ASan heap checks cannot be assumed to cover MiMalloc.

Pass a fresh empty index to each shared case when adding an adapter.
Run borrowed data cases only for adapters whose lifetime policy permits them.

- Seven entries and 23 endpoint choices give 529 ordered pairs of bounds.
  Compare complete rows to an independent `BTreeMap` ordered by user key
  and reversed writer ID. Include both ID extremes, missing keys, open
  and closed ends, and empty or reversed intervals.
- Check tombstones, duplicate refusal, removal of one sibling version,
  a retained non-cloning result after cursor drop, and an exclusive
  restart after the processed key disappears. Reinsert the removed key
  with a tombstone. A fresh lookup must return the tombstone while the
  retained handle still reads the original value.
- Pause an open cursor while deleting one version and inserting another.
  The cursor must preserve the order and coverage of continuously present
  entries within the upper bound. A fresh scan must see both changes.
- Replace a possibly prefetched version with a tombstone at the same
  composite key. The cursor may return the old row, the new tombstone or
  neither. It must never return the key twice or skip its stable neighbor.

The `DomainGuard` tests use a real coordinator with a no-op I/O manager
so they can run without kernel I/O support. In each of 256 rounds, one
reactor pauses a bounded scan while another deletes and reinserts an
interior key. A second replacement races with the rest of the scan.
The cursor may omit the key or return the version present at open or
one of the two replacements. It must never return an older version.
A fresh lookup after both replacements must see the second one before
the next round starts.

The [supervisor](../tests/version_index/supervisor.rs) gives the scan
process 30 seconds, including reactor startup and shutdown. It must observe
the child's exit or stall signal strictly before the current deadline.
Each child starts a 35-second watchdog that runs independently of the
parent. Individual channel waits have a 10-second timeout.

- Stall the writer while the cursor is open. Once the parent observes the
  signal, it limits the remaining time to 100 milliseconds. Check this
  transition with 25, 100 and 1,000 milliseconds remaining on the original
  deadline. The parent must stop and reap the child.
  A timeout before the signal or an independent exit
  fails this control. Before its five-second fallback panic, the writer
  emits a marker. The supervisor drains stdout and rejects that marker
  even if it killed the child during unwinding. A regression test emits
  both markers immediately and waits for a real kill. The stall control
  must reject this run with the fallback diagnostic.
- Use a 150-millisecond base deadline for a silent child. The parent must
  stop and reap it without crediting a writer signal. The test allows up
  to 10 seconds for scheduling delays to catch reuse of the 30-second limit.
  Repeat in stall mode and require the missing-signal diagnostic.
- All three synthetic children (silent, stall signal only, or both writer
  markers) exit with code 125 when stdin reaches EOF, including on parent
  exit. The watchdog uses code 124. To reproduce an independent exit after a live
  poll at expiry, close stdin and simulate a successful kill request.
  Both scan and stall modes must reject the real exit status returned
  by the wait. The preceding deadline tests use real kill requests.

The supervisor expects SIGKILL on Unix and exit code 1 on Windows after a
forced stop. The tests assume no external SIGKILL and reserve code 1 for
the supervisor on Windows. Those statuses alone cannot identify the sender.

A separate test deletes a counted payload, drops the cursor and verifies that the result
handle stays readable and blocks the second epoch advance. After release,
the domain reclaims the payload exactly once while the index is still live.

The V2 commit-order oracle stays independent of this trait. V3 must
repeat these tests on the production adapters, including reclamation,
concurrent writes and cooperative task interleavings. It must also
exercise the engine's translation of user ranges and snapshot visibility
across batches. The local vector and the two skip list configurations
are test fixtures.

## 5. Non-goals

- Collection correctness and reclamation (starfish-core/-epoch scope; this crate consumes the
  safe APIs and never retires nodes).
- Distributed WAL/Paxos (future `starfish-wal-server`; will get its own spec-first treatment —
  consensus is Veil's home turf).
