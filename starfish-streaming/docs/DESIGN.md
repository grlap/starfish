# Starfish streaming design

**Status:** PROPOSED — NOT IMPLEMENTED
**Crate:** starfish-streaming
**Key files:** src/lib.rs, README.md

## Purpose

Starfish streaming combines durable queues and SQL tables in one transactional
system. Producers publish events, application-written consumers process them,
and applications query the resulting state. Processing can atomically update
tables, emit output events, and acknowledge input messages.

The primary contract is that a committed acknowledgement and its database
effects survive or roll back together. Applications do not need to coordinate a
queue acknowledgement with an independent database commit.

This document describes intended behavior. The crate currently contains only
library scaffolding; it provides no queue, SQL engine, persistence, or replication.

## Data model

| Object | Responsibility |
|---|---|
| Stream | An append-only sequence of events divided into ordered partitions, with explicit retention. |
| Event | An immutable record with stream identity, partition, offset, routing key, and payload. |
| Subscription | Independent durable processing progress for a consumer group over a stream. |
| Delivery | A temporary right to process an event, identified by a token that can expire or be revoked. |
| SQL table | Mutable, indexed rows containing processed events, current entity state, aggregates, or other application data. |
| Processing transaction | Atomic table mutations, input acknowledgement, and optional output appends within one partition. |

Consumers in the same subscription share the work; separate subscriptions can
process the same event independently. Ordering is defined per partition, with no
global event order across partitions.

Acknowledgement records successful processing for one subscription. It does not
immediately remove the event from the stream, and it never removes table rows.
Tables have their own lifetime and can outlive the event history that produced
them. Retained history permits replay into a new subscription or a new view.

## Processing example

An `orders` stream receives an `OrderPlaced` event containing an order ID,
customer ID, and amount. Events and rows are routed by customer ID so an order
and that customer's aggregate can be updated inside the same partition.

The following is illustrative SQL, not an implemented dialect or API:

```sql
CREATE TABLE orders (
    customer_id BIGINT NOT NULL,
    order_id BIGINT NOT NULL,
    amount DECIMAL(18, 2) NOT NULL,
    status VARCHAR(32) NOT NULL,
    PRIMARY KEY (customer_id, order_id)
);

CREATE TABLE customer_totals (
    customer_id BIGINT PRIMARY KEY,
    total DECIMAL(18, 2) NOT NULL
);
```

A consumer obtains a delivery token and opens a processing transaction bound to
that token. Within the transaction it runs parameterized statements:

```sql
INSERT INTO orders (customer_id, order_id, amount, status)
VALUES (:customer_id, :order_id, :amount, 'received');

INSERT INTO customer_totals (customer_id, total)
VALUES (:customer_id, :amount)
ON CONFLICT (customer_id)
DO UPDATE SET total = customer_totals.total + EXCLUDED.total;
```

The transaction may also append an `OrderAccepted` output event. Its commit
includes the input acknowledgement. SQL statements run in this transaction's
context; executing them through an unrelated connection would not provide the
same atomicity.

Applications can query the results:

```sql
SELECT order_id, amount, status
FROM orders
WHERE customer_id = :customer_id;

SELECT total FROM customer_totals WHERE customer_id = :customer_id;
```

Tables support both an immutable row per processed event and mutable state
derived from many events. The processing function chooses the representation.

## Atomic processing and recovery

A processing commit contains the subscription and input identity, delivery
generation, table mutations, and any output events. The durable transaction
representation may span records; recovery must recognize a complete commit and
must never expose a partially recovered transaction.

At commit, the server validates that the delivery is still current and that the
input has not already been acknowledged by this subscription. That validation
and the mutations belong to the same serialization boundary. A retry cannot
apply the writes again merely because it carries an older delivery token.

| Failure point | Required result |
|---|---|
| Before durable commit | No table effects, output events, or acknowledgement become committed; the input can be redelivered. |
| After durable commit, before the client receives success | Recovery retains every effect; retry or status lookup identifies the existing commit without applying it again. |
| After delivery expiration or reassignment | The old consumer's commit is rejected by the delivery generation check. |
| During recovery | Only complete committed transactions are made visible, with their progress metadata. |

The system provides at-least-once delivery and intends exactly-once committed
effects per subscription and input identity. Consumer code may execute multiple
times. External effects such as sending email or charging a payment provider
are outside this transaction; applications need idempotency or an output event
whose downstream consumer handles that boundary.

Producer retries are a separate concern. An explicit producer identity and
sequence or idempotency key is needed to deduplicate a publish whose response
was lost. Two accepted events with different identities remain distinct inputs,
even if their payloads are identical. Deduplication retention must be specified
before promising an unlimited retry window.

## Partition ownership and transactions

The first implementation has one partition and one active delivery at a time
per subscription on that partition. This makes committed progress a contiguous
offset and preserves input order. Parallelism is introduced across partitions;
out-of-order acknowledgements within one partition require a separate design.

Input acknowledgement, table keys, and output events in one processing
transaction must belong to the same transaction partition. The server rejects
transactions that cross this boundary. Partitioning is an explicit data-model
choice: aggregates for a customer can be local when events and rows share that
customer's routing key; global aggregates require another processing stage or a
future distributed transaction protocol.

Initial transactions should serialize within a partition, avoiding lost updates
between subscriptions that modify the same table. Implementing concurrent
execution later requires a specified isolation and conflict-detection protocol.

Distributed ownership will require a monotonically advancing ownership term,
durably enforced by the storage/replication layer. A paused former owner must
not commit after a replacement takes over. A time-based lease alone does not
establish that guarantee. The replication protocol remains an open choice.

## Queries and freshness

The initial query surface targets table creation, inserts, updates, deletes,
key lookups, and indexed range queries with simple predicates. The SQL dialect,
parser, supported types, and planner are design choices to resolve before
implementation. Joins, distributed scans, and analytical SQL are later scope.

Queries observe committed table state and never a partial processing
transaction. A query uses a consistent snapshot within its partition. The first
implementation serves reads from the authoritative owner; follower reads need
an explicit consistency contract before being added.

Publishing an event confirms durability, not completion of processing. A publish
returns a stream partition and offset. A subscription exposes its contiguous
committed processing position. A caller can wait for that subscription to reach
a position, then query a snapshot at least as recent as that processing commit.

Freshness is specific to a subscription and partition. Multiple partitions need
a vector of positions rather than a single global watermark. A freshness wait
can time out if processing stalls. Reaching an offset proves that the designated
processor committed through it; the actual table changes still depend on the
processor's application logic.

## Retention and backpressure

Stream retention, subscription progress, and table storage are independent.
The initial safe policy must not silently discard unprocessed events needed by
an active subscription. Storage quotas apply backpressure to publishing when
retention cannot advance; operators can explicitly expire a subscription or
accept a documented history gap to release that constraint.

Replay is possible only from retained history or an explicitly supported
checkpoint. Replaying into an existing table can duplicate application effects;
rebuilding a view should use a new table generation and a separate subscription.
Deleting a subscription must not implicitly delete its output tables.

Delivery batches, in-flight payloads, transaction size, query results, and output
appends require bounds. Slow consumers must not cause unbounded memory growth.
Retry delay, poison-event handling, and dead-letter routing need explicit
policies; the initial ordered subscription blocks on a failing event rather than
silently skipping it.

## Relationship to the workspace

```text
Publish API       Consumer transaction API       SQL query API
     |                       |                        |
     +---------------- starfish-streaming ------------+
                             |
                Shared transaction and storage layer
                streams + progress + tables + indexes
                             |
                  durable log and checkpoints
                             |
                     starfish-reactor I/O
```

These are logical boundaries, not deployed services or current dependencies.
`starfish-reactor` supplies the prospective execution and I/O foundation.
`starfish-storage` is the intended place for reusable durability, transaction,
and index mechanisms, but remains scaffolding itself. In-memory collections
from `starfish-core` do not by themselves provide durable table storage.

`starfish-streaming` owns the stream/subscription and processing contract, plus
the integration that exposes processed tables for SQL queries. A shared SQL
component may eventually serve both this crate and `starfish-db`; no parser or
query crate is selected here. Existing references to a future `starfish-stream`
in the database design are historical proposals, not an implemented dependency
or a commitment to Kafka compatibility.

Start with one process and local storage. Separating brokers, log storage, and
query workers introduces additional failure boundaries and should follow a
verified local transaction contract. Distributed queues remain the intended
direction; arbitrary cross-partition SQL transactions are outside the initial
scope. MySQL/Pulsar/Kafka protocol compatibility and SQL-defined streaming
transformations are also outside that scope.

## Verification requirements

Follow the workspace [verification strategy](../../docs/VERIFICATION.md) and
the storage crate's [spec-first requirements](../../starfish-storage/docs/VERIFICATION.md).
The processing and recovery model must be checked before implementing durable
protocols. These properties define acceptance criteria, not existing coverage:

| Property | Required invariant |
|---|---|
| STR-1 Atomic processing | A recovered transaction contains all of its table mutations, output events, and acknowledgement, or none. |
| STR-2 Durable acknowledgement | A successful publish or processing commit survives failures within the stated durability contract. |
| STR-3 Duplicate suppression | Repeated delivery and commit retries do not apply committed effects twice for the same subscription and input. |
| STR-4 Fencing | An expired delivery or superseded owner cannot commit new effects. |
| STR-5 Query visibility | Queries see only committed state and satisfy any requested processing position before returning a snapshot. |
| STR-6 Progress and retention | Progress never skips an uncommitted input; retention never silently removes required history. |

The first model should explore a bounded partition with competing consumers,
delivery expiration, commit retries, crashes at every durable-write boundary,
and truncated log tails. Its bounds and excluded failure classes must be stated.
Implementation tests should replay model traces and inject torn writes, failed
flushes, and lost responses. Replication subsequently requires partition and
stale-owner scenarios under an explicit fault model.

An end-to-end acceptance scenario publishes orders, processes them into the two
tables above, interrupts execution at each commit boundary, recovers, retries,
and verifies table totals, output events, and subscription positions against a
reference history. A publish/consume throughput benchmark cannot substitute for
this recovery oracle.

Work items and implementation status belong in the Engram backlog epic
`starfish-streaming backlog`; this document carries the design and its contracts.
