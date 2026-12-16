# starfish-streaming

**Status:** DESIGN ONLY — library scaffolding, no runtime implementation.

`starfish-streaming` is a proposed queue and database service that keeps processed
event results in ordinary SQL tables. A consumer can update tables, append output
events, and acknowledge its input in one atomic transaction within a partition.
Applications query the resulting state directly through SQL.

```text
Producer -> durable stream -> consumer transaction -> SQL tables -> queries
                                      |
                                      +-> acknowledgement and output events
```

Streams retain event history, subscriptions track independent consumer progress,
and tables retain processed state. Acknowledging an event does not delete its
table effects. Event retention and table lifetime are separate policies.

The first proposed implementation is a single-node service with one partition,
application-written consumers, and a bounded SQL surface. Replication and
distribution follow once local recovery and atomic processing are verified.

See [Design](docs/DESIGN.md) for semantics, examples, architecture, scope, and
verification requirements. Task status lives in the Engram backlog epic `starfish-streaming backlog`.

The crate currently has no dependencies or public runtime API. Its scaffold can
be checked with `cargo check -p starfish-streaming`.
