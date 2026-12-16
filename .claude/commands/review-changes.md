---
name: review-changes
description: Run targeted gates for changed crates, then delegate /review-code to Codex and Claude through TermAl.
metadata:
  termal:
    title:
      strategy: default
---

Run unsandboxed checks and complete tests for the changed crates, then delegate `/review-code` to both Codex and Claude through TermAl delegation sessions.

**IMPORTANT: NEVER perform Git commits, pushes, or remote tracker sync without explicit user approval. Read-only git commands (`diff`, `status`, `ls-files`, `show`, etc.) may be executed freely. Mutating git commands (`add`, `stash`, `checkout`, reset operations, etc.) may only be used when the current session write policy allows workspace mutation.**

**IMPORTANT: The parent quality gates MUST run outside the execution sandbox, using the host's escalation or unsandboxed-command mechanism. Request the required authority before running the first Cargo command. Apply unsandboxed execution to `cargo fmt`, `cargo check`, `cargo clippy`, and `cargo test`; they need normal access to the workspace, Cargo registry/cache, toolchains, target directory, processes, and test resources. Never fall back to sandboxed Cargo execution or substitute an isolated `CARGO_HOME`. If unsandboxed execution is unavailable or denied, stop before `cargo fmt` and report that `/review-changes` cannot run its required gates.**

**IMPORTANT: This command must use TermAl MCP delegation tools to attempt exactly two reviewer session spawns. Do NOT use raw `claude -p`, Codex platform subagents, Claude Task agents, shell polling, raw HTTP, nested TermAl delegations, or any non-TermAl MCP review path to spawn or wait for reviewers. The delegated child sessions execute `/review-code` in read-only TermAl reviewer mode, where nested reviewer spawning is explicitly disabled. If the required TermAl MCP tools are unavailable, stop and report that `/review-changes` requires the TermAl delegation MCP bridge.**

Delegated child reviewers run with `writePolicy: readOnly`. They may use read-only git/file inspection commands freely, but must not edit files, run mutating git commands, launch nested reviewer agents, run quality gates, or call `engram`. The parent session exclusively owns compilation, tests, lint, formatting checks, and Engram updates.

Required MCP tools:
- `termal_spawn_session`
- `termal_get_session_status`
- `termal_get_session_result`
- `termal_resume_after_delegations`

## Step 1: Confirm review target and package scope

Work from the checkout under review. Inspect `git status --short`,
`git diff --name-only --no-renames`, `git diff --cached --name-only --no-renames`
and `git ls-files --others --exclude-standard`. Use the union of these paths.
Include deletions, both sides of moves and new files inside untracked directories.
Exclude other worktrees and unrelated edits outside the requested change. If
there are no changes to review, tell the user and stop.

**Targeted gate by default.** Report the selected package names and why before
running Cargo. Recompute the selection for each new review round.

- Resolve each path to its owning workspace package using the nearest package
  `Cargo.toml` and its `[package].name`. Use the previous manifest for deleted
  paths. Include each changed crate once, including changes under `tests/`.
- For shared files such as a root manifest, lockfile or build script, identify
  the affected packages from the diff and dependency graph. For a removed
  crate, check surviving affected callers. Explain any unresolved scope.
- Respect a narrower user request. For documentation or tooling changes alone,
  validate the changed material directly and report which Rust gates were
  skipped. An empty package list must never produce unscoped Cargo commands.
- Only run a full workspace gate on explicit user request. CI keeps its own
  workspace gates. A failed targeted run does not expand the scope.

## Step 2: Parent quality gates

Only the parent runs gates, unsandboxed and before spawning reviewers. Test
each selected crate in full, including unit, integration and documentation
tests. A filtered regression run is useful during development and does not
replace the package suite. Dependencies may build normally.

In the commands below replace `PKGS` with one `-p NAME` per selected package.
For a change spanning HTTP, QUIC and reactor, use
`-p starfish-http -p starfish-quic -p starfish-reactor`. Run the ordinary steps
with `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` unset.

1. `cargo fmt PKGS`
2. `cargo check PKGS` before any all-targets check. This production build keeps
   dev-dependency features from masking accidental use of test hooks.
3. `cargo check PKGS --all-targets`
4. `cargo clippy PKGS --all-targets -- -D warnings`
5. Run the lifecycle checks and lint below when applicable.
6. `cargo test PKGS` and `cargo test --release PKGS`
7. Run the lifecycle tests below when applicable.

### Lifecycle checks for HTTP and QUIC

Use only the selected members of `starfish-http` and `starfish-quic` here.
Skip these steps when neither is selected. For the example above, `NAMES` is
`starfish-http starfish-quic` and `LIFE` is `-p starfish-http -p starfish-quic`.
Replace `FEATURE` with `starfish-http/lifecycle-test-support` when HTTP is
selected and `starfish-quic/test-support` for QUIC alone.

- At step 5 run `bash .github/scripts/check-lifecycle-isolation.sh NAMES`
  with Cargo on PATH (Git Bash on Windows). This script owns the feature-only
  check and both QUIC isolation probes. Keep the probes even for HTTP alone.
  For a CRLF checkout, use `tr -d '\r' < .github/scripts/check-lifecycle-isolation.sh | bash -s -- NAMES`.
- For the following commands only, set
  `RUSTFLAGS="--cfg starfish_quic_unstable_test_hooks"` and keep
  `CARGO_ENCODED_RUSTFLAGS` unset. Finish step 5 with the following commands.
  - `cargo check --release LIFE --all-targets --features FEATURE`
  - `cargo clippy LIFE --all-targets --features FEATURE -- -D warnings`
  - `cargo clippy --release LIFE --all-targets --features FEATURE -- -D warnings`
- At step 7 run `cargo nextest run LIFE --features FEATURE` and
  `cargo nextest run --release LIFE --features FEATURE`. Some lifecycle
  regressions compile only without debug assertions.

For an explicitly requested full gate only, use `--all` for formatting,
`--workspace` for both package selectors, the HTTP lifecycle feature and
no arguments to the isolation script. Preserve the repository's separate
reclamation and reactor lock/wait-one gates when their documented triggers
apply. Report the actual scope, profiles, failures and skips.

Skip benchmarks. Include formatting changes in the review. Stop and report a
failed gate before delegation. Report check warnings and continue. Treat Clippy
warnings as errors. Build output under `target/` is expected.

## Step 3: Spawn delegated reviewers

Using `termal_spawn_session`, create two child delegation sessions from the current parent session:

1. Codex reviewer
   - Agent: `Codex`
   - Prompt: `/review-code`
   - Mode: `reviewer`
   - Write policy: `readOnly`
   - Title: `Codex /review-code`

2. Claude reviewer
   - Agent: `Claude`
   - Prompt: `/review-code`
   - Mode: `reviewer`
   - Write policy: `readOnly`
   - Title: `Claude /review-code`

Use read-only delegation sessions so reviewers see the exact current worktree, including untracked files. Do not request `isolatedWorktree` until TermAl can guarantee that isolated delegation snapshots include untracked files.

If either spawn fails, report the failure clearly and stop unless one reviewer was already created. If one exists, continue to Step 4 for that reviewer and mark the missing reviewer as failed.

## Step 4: Wait for reviewers

Use TermAl MCP wait/fan-in tools to wait for all successfully created reviewers.

Call `termal_resume_after_delegations` with the delegation ids and `mode: "all"`, report the wait id and reviewer child session ids, then stop this turn immediately. Do not continue to Step 5 until TermAl resumes the parent with the fan-in prompt.

Never use `termal_wait_delegations`, shell commands, raw HTTP polling, or session-log polling for this workflow. The backend resume wait queues its result as the next parent prompt; keeping the parent turn active can prevent that queued prompt from running.

## Step 5: Consolidate results

After the reviewers finish, use `termal_get_session_status` as needed and `termal_get_session_result` for every created delegation. Present a concise fan-in:

```markdown
# Delegated Review

## Codex /review-code
- Status: ...
- Findings: ...
- Changed files: ...
- Commands run: ...

## Claude /review-code
- Status: ...
- Findings: ...
- Changed files: ...
- Commands run: ...

## Consolidated Action
- Gate scope, package names, profiles and results: ...
- Critical/High: ...
- Medium/Low: ...
- Notes: ...
```

Deduplicate findings. If both reviewers report the same issue, merge it and note that both caught it.

## Step 6: Update Engram

The parent owns tracker writes. For every actionable finding, test gap, stale tracker item, or follow-up:

1. Search Engram first so the review does not create a duplicate.
2. Update or comment on an existing issue when it already covers the finding.
3. For new crate-specific work, create a child of the crate epic (resolve its ref as described in AGENTS.md) with `engram work add "<title>" --under <epic-ref> --kind <bug-or-task> --priority <0-4> --label crate:<crate-name>`.
4. Create cross-workspace tooling or documentation work without a crate parent when no crate epic is appropriate.
5. Close an issue only when the reviewed changes demonstrably satisfy it, using a concrete closure reason.

Do not create issues for purely informational notes that require no action. If both reviewers report no actionable findings and no tracker cleanup is needed, tell the user `Engram is up to date — no changes needed.`

Once the gates begin, keep the reviewed sources and tests unchanged apart from the selected formatting step. After review, limit changes to Engram updates.
