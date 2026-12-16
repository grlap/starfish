# Starfish - Project Instructions

Follow the [project directory rule](AGENTS.md#project-directory) for all worktrees and review sessions.

## Architecture

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for system overview, crate dependency graph, and key design decisions.

- **starfish-core** provides a sequential `Treap` with exclusive writes and concurrent collections (`SkipList`, `SortedList`, `SplitOrderedHashMap`, `SkipTrie`, `YFastTrie` and the segmented MPSC queue).
- **starfish-crossbeam**: Epoch-based memory-safe wrappers using crossbeam-epoch
- **starfish-epoch**: Custom epoch-based memory reclamation integrated with Coordinator/Reactor
- **starfish-reactor**: Cross-platform async I/O reactor (io_uring, kqueue, IOCP) + cooperative task scheduler
- **starfish-http**: HTTP/1.1 and HTTP/3 client and server (RFC 9112, RFC 9114)
- **starfish-quic**: QUIC transport protocol (RFC 9000, RFC 9001, RFC 9002)
- **starfish-tls**: Async TLS/SSL using rustls
- **starfish-storage** defines the ordered `VersionIndex` interface. The bounded MVCC model lives in `starfish-storage/tests/mvcc_v2`. The engine is planned.
- **starfish-streaming**: Proposed transactional durable queues with SQL-queryable processed state (design scaffold)
- **starfish-db** outlines a planned transactional database with stream processing.

## Documentation Rules

Hierarchical documentation — all three levels must stay in sync.

**Level 1 — File-level** (`//!` module docs): Every `.rs` file begins with `//!` explaining what it does, key types, and important invariants.

**Level 2 — Crate-level** (`<crate>/README.md`): Purpose, modules list, key types & traits, usage example.

**Level 3 — Root** (`README.md`): Project overview, crate table with links.

When modifying code:
- **Changing a file's purpose or public API** → update its `//!` doc comment
- **Adding/removing a module or public type** → update the crate `README.md`
- **Adding/removing a crate** → update root `README.md`

## Design Docs

Design docs live per-crate in `<crate>/docs/`. Central index: [docs/DESIGN-INDEX.md](docs/DESIGN-INDEX.md).

Every design doc should have a status header:
```markdown
**Status:** NOT IMPLEMENTED | IN PROGRESS | IMPLEMENTED | SUPERSEDED
**Crate:** starfish-core
**Key files:** src/data_structures/sorted/skip_list.rs
```

## Testing Conventions

- Integration tests: `<crate>/tests/`
- Reusable test harness: `starfish-core/src/common_tests/` (trait-based tests for all SortedCollection implementations)
- Every public trait should have tests exercising each method
- Use `cargo nextest run` for parallel test execution

### Lock-free reclamation validation gate

Debug-only runs are insufficient for lock-free reclamation changes — `DeferredGuard` never
frees (masks UAF/ABA), and even debug+ASan misses windows that need release-speed churn (a
real release-only SIGSEGV shipped past both, 2026-06-10). Changes touching collection marks,
unlink, retirement, or the `linked_height` handshake must pass items 1–3. Changes touching the
segmented MPSC queue's reservation, producer-activity, or retired-block protocol must pass item
4.

1. **Epoch domain + EpochGuard ASan** on the epoch and collection stress tests:
   - `RUSTFLAGS=-Zsanitizer=address cargo +nightly test -p starfish-epoch --target x86_64-unknown-linux-gnu` (library plus `epoch_test` and `domain_guard_test` integration tests)
   - `RUSTFLAGS=-Zsanitizer=address cargo +nightly test -p starfish-crossbeam --target x86_64-unknown-linux-gnu --test skip_list_map_epoch --test skip_list_map_reclamation --test skip_list_pair_epoch --test sorted_list_map_epoch --test skip_trie_map_epoch`
   - `RUSTFLAGS=-Zsanitizer=address cargo +nightly test -p starfish-core --target x86_64-unknown-linux-gnu --test map_collection_tests` (covers deterministic synchronous-reclaim `repin_with`/`repin_key` fixtures)
2. **Release-mode loops** (the windows are timing-dependent; loop ≥10×, ideally with
   freed-memory poisoning). Each iteration must run both:
   - `MALLOC_PERTURB_=<1-255> cargo test --release -p starfish-epoch`
   - `MALLOC_PERTURB_=<1-255> cargo test --release -p starfish-crossbeam`
3. **Release + debug-assertions** so the retire-while-reachable canary
   (`SkipList::debug_assert_unreachable`, with per-path `unlink_at_level` reason codes) runs at
   release timing. Run both:
   - `RUSTFLAGS="-C debug-assertions=yes" cargo test --release -p starfish-epoch`
   - `RUSTFLAGS="-C debug-assertions=yes" cargo test --release -p starfish-crossbeam`

4. **Segmented MPSC queue reclamation** on the actual queue implementation:
   - Loom (release profile, isolated target dir): `CARGO_TARGET_DIR=target/loom RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 cargo test --release -p starfish-core --lib data_structures::queue::mpsc::loom_tests`
   - Miri, seeds 0, 1, and 2: `MIRIFLAGS="-Zmiri-seed=<seed>" cargo +nightly miri test -p starfish-core data_structures::queue::mpsc::tests`
   - Linux ASan: `RUSTFLAGS=-Zsanitizer=address ASAN_OPTIONS=detect_leaks=1 cargo +nightly test -p starfish-core --target x86_64-unknown-linux-gnu data_structures::queue::mpsc::tests -- --skip final_drop_finishes_all_values_then_resumes_the_first_panic`, then the same prefix with `--test mpsc_queue_stress`
   - Release loop ≥10× with distinct `MALLOC_PERTURB_` values: `cargo test --release -p starfish-core --test mpsc_queue_stress`
   - Release + debug assertions: `RUSTFLAGS="-C debug-assertions=yes" cargo test --release -p starfish-core data_structures::queue::mpsc::tests` and `RUSTFLAGS="-C debug-assertions=yes" cargo test --release -p starfish-core --test mpsc_queue_stress`

   The destructor-panic test is excluded only from leak-detection lanes because
   `ReclaimPanics` deliberately retains secondary panic payloads; run it in the ordinary and
   release+debug-assertions lanes.

The script `.github/scripts/check-reclamation-gate.sh` runs items 1–3 on dedicated multi-core Linux/macOS hardware. ASan runs the core `map_collection_tests` directly. The Linux release loops disable glibc tcache so small system allocations also receive free-time perturbation. The poisoned release loops run the epoch and crossbeam suites, exercising core collections through crossbeam. The epoch suite also runs at release timing with debug assertions. Its global `EpochAlloc` wraps `MiMalloc`, so its allocations bypass ASan heap-UAF and system allocator poisoning (`w-9216a67b1f41`).

For crash hunts: gdb -batch loops beat core dumps (apport eats them on Ubuntu).

## Reactor Lock / Wait-One Validation Gate

Changes to the cooperative lock cancellation handshake or wait-one signal,
timeout, activation-delivery, or enqueue-refusal state must pass the Loom suite
for the production waiter atomics and modeled lock release loop in an isolated
target directory:

```bash
CARGO_TARGET_DIR=target/loom-reactor RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 cargo test --release -p starfish-reactor --lib loom_model_tests
```

The `loom_model_tests` filter is required: `--cfg loom` substitutes Loom atomics
into production wait-one and lock state types, so ordinary unit tests must not
run outside `loom::model` under that configuration.
`loom` is a target-gated dev dependency because every substitution is also
gated by `test`; never set `--cfg loom` for a production or downstream
application build.

The same changes must also run the real cross-thread release/cancellation races
in release mode with at least 10 iterations (64 is the recommended routine
lane):

```bash
STARFISH_LOCK_RACE_ITERATIONS=64 cargo test --release -p starfish-reactor --test lock_tests
```

## Issue Tracking

Use Engram for project work. Run commands from the checkout containing
`.engram-project`. In a standalone PowerShell session on this Windows host,
use the existing local store and keep one session ID for the duration of the task. Preserve any values supplied by the host.

```powershell
if (!$env:ENGRAM_HOME) { $env:ENGRAM_HOME = Join-Path $env:USERPROFILE '.engram' }
if (!$env:ENGRAM_SESSION_ID) { $env:ENGRAM_SESSION_ID = [guid]::NewGuid().ToString() }
engram readiness --json
engram work ls --ready
```

Inspect the task with `engram work show <ref>`, claim it with
`engram work claim <ref>`, and record the result in the same session with
`engram work done <ref> "<summary>"`.

Find the crate epic with `engram work ls --search "<crate-name> backlog"`.
Use its work ref to add a task with
`engram work add "<title>" --under <epic-ref> --label crate:<crate-name>`.
Inspect the epic with `engram work show <epic-ref>` for prerequisites and
`engram work ls --under <epic-ref>` for children. Keep live backlog and status in Engram.

Track follow-ups in Engram, run the relevant quality gates, then report changed
files, validation, and issue status. Use `engram work remember` for durable
project guidance. Git commits, pushes, and remote tracker sync require
explicit user approval.

Before closing a fixed issue, lift any durable, non-obvious engineering insight it carries — invariants, memory-ordering/linearizability rationale, RFC-compliance subtleties, security reasoning — into the relevant code docs (`//!` headers, doc comments, or `// SAFETY:` comments) so the "why" survives at the code.

## Build & Test

```bash
cargo test              # Run tests in the default feature set
RUSTFLAGS="--cfg starfish_quic_unstable_test_hooks" cargo nextest run --features starfish-http/lifecycle-test-support  # Include invalid-state lifecycle regressions
RUSTFLAGS="--cfg starfish_quic_unstable_test_hooks" cargo nextest run --release --features starfish-http/lifecycle-test-support  # Include release-only lifecycle regressions
cargo bench             # Run benchmarks
cargo clippy            # Lint
```

Some defensive lifecycle regressions are intentionally compiled only under
`#[cfg(not(debug_assertions))]`; the release test lane is therefore required in
addition to the default debug suite and must not be replaced by it.

## Code Review

`/review-code` inspects staged, unstaged and untracked changes inline in a
read-only sandbox. It never edits files, runs gates, spawns reviewers or
updates Engram.

`/review-changes` defaults to a **targeted gate**. Follow the package
selection and command sequence in [review-changes.md](.claude/commands/review-changes.md).
Use explicit `-p` selectors for formatting, production checks, all-target
checks, Clippy and full debug and release tests of the changed crates.
Run the production check before all-targets. For HTTP or QUIC, keep the
scoped lifecycle isolation script and both debug and release lifecycle
lanes. Keep the special validation gates in this file when their triggers apply.
A full workspace gate requires an explicit user request. CI is unchanged.

The parent runs gates unsandboxed. If that access is unavailable, stop
before Cargo. After the gates pass, the parent delegates `/review-code` to
one read-only Codex and one read-only Claude session through TermAl,
consolidates both reports and updates Engram.

### Mandatory Review Barrier

Once any review delegation is launched, the parent enters a strict read-only
wait state. Until **every reviewer scheduled for that round has reached a
terminal state** and the parent has retrieved and consolidated **all** results,
the parent must not:

- edit, create, delete, rename, format, or generate workspace files;
- run builds, checks, tests, Clippy, benchmarks, coverage, or formatters;
- run Git inspection or mutation commands, Engram commands, or unrelated shell
  commands; or
- launch another review round.

During this barrier, the only permitted actions are reviewer-status waits,
review-result retrieval, and concise progress updates to the user. A timeout,
truncated response, interrupted turn, missing result, or uncertain reviewer
state means the review is **still running**; resume waiting and do not touch the
workspace. One completed reviewer never releases the barrier while another is
pending.

After all reviewers complete, first consolidate every finding against the same
reviewed snapshot. Only then may the parent modify the workspace. Any mutation
invalidates that review snapshot, so all fixes and quality gates must finish
before launching a new review round. Never overlap review execution with
workspace work, even when the intended edit appears unrelated or harmless.

Reviewer lenses live in `.claude/reviewers/*.md`. Add a new `.md` file = add a new reviewer. Current lenses:
- **correctness** — logic errors, edge cases, concurrency bugs
- **architecture** — crate boundaries, pattern consistency, public API
- **safety** — unsafe code, SAFETY comments, aliasing, UB, memory ordering
- **documentation** — doc sync (//! comments, READMEs, design docs, Engram issues)
- **testing** — test coverage for changes, edge cases, regression tests

## Agent Commands

| Command | Domain | Purpose |
|---------|--------|---------|
| `/review-code` | Review | Inspection-only multi-lens review of local changes |
| `/review-changes` | Review | Targeted gates for changed crates, then Codex and Claude TermAl reviews |
| `/sync-docs` | Docs | Sync all 3 documentation levels across workspace |
| `/sync-docs-crate <crate>` | Docs | Sync one crate's documentation |
| `/audit-docs` | Docs | Report doc staleness (read-only) |
| `/sync-design-index` | Design | Regenerate `docs/DESIGN-INDEX.md` |
| `/check-design-drift` | Design | Detect code vs design doc divergence (read-only) |
| `/audit-test-coverage` | Tests | Find untested public APIs (read-only) |
| `/gen-test-stubs <crate>` | Tests | Generate test skeletons for gaps |
| `/sync-test-docs` | Tests | Match design doc test sections to actual tests |
