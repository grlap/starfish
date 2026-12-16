Audit test coverage by analyzing the public API surface vs existing tests. Do NOT modify files — report only.

Arguments: $ARGUMENTS (optional crate name, e.g., "starfish-core". If omitted, audit all crates with real implementation.)

## Step 1: Identify target crates

If a crate name is provided, audit only that crate.
Otherwise, use the workspace members in `Cargo.toml` and audit each crate
with an implemented public API. Skip design-only scaffolds such as
`starfish-db` and `starfish-streaming` until they expose an API.
Include `starfish-storage`'s `mvcc` module and root re-exports. Exclude
the planned engine and production adapters from the coverage denominator.

## Step 2: Map public API surface

For each target crate:

1. Start at `src/lib.rs`. Follow externally reachable modules recursively,
   including inline modules. Resolve public re-exports at every level,
   including renamed and glob imports from private modules. Include items
   available only through a module path, such as
   `starfish_http::h3::H3HeaderFields`. Exclude items with no external path.
2. Include public items available under the audited feature set.
   - `pub fn` — functions and inherent methods
   - `pub struct` — public structs
   - `pub trait` — traits and their associated items, including default methods
   - `pub type` — public type aliases
   - `pub enum` — public enums
   - Public constants, statics and exported macros
   - `impl Trait for Type` — trait implementations
3. Count each definition once per crate and record all public paths for
   matching tests. For example, `starfish_storage::VersionIndex` and
   `starfish_storage::mvcc::VersionIndex` identify the same trait. A
   declared `pub type` has its own API entry even when it names an
   existing type.

## Step 3: Map existing tests

For each target crate, trace tests from their entry points.

1. Inspect unit tests in the crate sources and integration targets in
   `<crate>/tests/*.rs`, `<crate>/tests/*/main.rs` and explicit `[[test]]`
   entries in `Cargo.toml`. Follow their modules, including inline modules.
2. Include `#[test]`, test-generating attributes such as `#[rstest]` and
   macro invocations that generate tests. Resolve imported names and inspect
   the cases, fixtures and helper calls to identify what each case exercises.
   For shared collection tests, follow calls into `starfish-core/src/common_tests/`
   and record which implementations each caller supplies.
3. Record target, feature and other conditions inherited from the test
   target, module or case, including `required-features`, `cfg` and
   `cfg_attr`. Flag ignored cases. For example, `polling_udp_recv_timeout`
   in `starfish-reactor/tests/io_networking_test.rs` generates IPv4 and IPv6
   cases on Windows. Report conditional coverage separately. If the source
   leaves a generated case unresolved, flag it for verification.
4. Check Rustdoc examples and distinguish compile-only examples from
   behavioral assertions.

## Step 4: Match API to tests

For each public item, check test usage through any of its public paths
and resolve local import aliases.

- Direct usage (a test references the resolved definition)
- Indirect usage through a helper or trait test instantiated for that item

For `starfish-storage`, map `MvccKey`, `MvccValue`, `MvccEntry` and
`VersionIndex` to the contract tests in `tests/version_index/` and the
examples in `src/mvcc.rs`. Report the independent `tests/mvcc_v2/` model
separately. Its histories check protocol rules without calling the public
index API.

## Step 5: Report

Present per-crate findings:

### starfish-core

**Coverage Summary**: X/Y public items exercised in the audited configuration.
State the target and features. Distinguish source inspection from actual
test runs and list ignored, conditional and unresolved cases separately.

| Public item | Kind | Coverage | Test location and conditions |
|-------------|------|----------|------------------------------|
| … | … | … | … |

**Untested items** (critical gaps):
- List items with no test coverage

**Modules with no integration tests**:
- List modules that have zero test files

**Stale tests** (reference removed/renamed items):
- List test files that import items that no longer exist
