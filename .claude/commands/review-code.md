---
name: review-code
description: Inspect staged, unstaged, and untracked changes using Starfish's specialized reviewer lenses.
metadata:
  termal:
    title:
      strategy: default
---

Inspect staged, unstaged, and untracked changes using multiple specialized reviewer lenses.

**IMPORTANT: NEVER perform Git commits, pushes, or remote tracker sync without explicit user approval. Read-only git commands (`diff`, `status`, `ls-files`, `show`, etc.) may be executed freely. Do not run mutating git commands (`add`, `stash`, `checkout`, reset operations, etc.) as part of this command.**

**IMPORTANT: `/review-code` is inspection-only in both direct and delegated sessions. Do NOT attempt to fix bugs, edit files, run mutating Git commands, or call `engram`. Report findings and suggested tracker follow-ups without changing the workspace or tracker.**

`/review-code` is safe to run in a read-only sandbox. It must not request unsandboxed or elevated execution.

**IMPORTANT: Do NOT run compilation, build, test, lint, benchmark, coverage, or formatting gates from `/review-code`, even when a command appears read-only. This includes `cargo check`, `cargo build`, `cargo test`, `cargo clippy`, and `cargo fmt`. The parent `/review-changes` session exclusively owns quality gates. Reviewers may inspect existing source, tests, configuration, diffs, and previously produced output.**

## Step 1: Get the changes

Run `git status --short`, `git diff`, `git diff --cached`, and `git ls-files --others --exclude-standard` to get all staged, unstaged, and untracked changes.

If there are no changes, tell the user and stop.

Also run `git diff --name-only` and `git diff --cached --name-only` to get the changed tracked files. Include the untracked-file list in the lens input because untracked files do not appear in `git diff`.

Do not read every full file upfront. Read files on demand when a diff or reviewer lens requires surrounding context.

## Step 2: Discover reviewers

Run `find .claude/reviewers -name "*.md" 2>/dev/null` to discover all reviewer lens files. Read each file and derive the reviewer name from its filename.

## Step 3: Run reviewer lenses inline

If the session prompt contains `You are a delegated child session for TermAl delegation`, do not use Task tool calls, Codex subagents, Claude Task agents, shell-launched agents, TermAl nested delegations, raw HTTP reviewers, or nested review commands. State in the final summary that nested reviewer spawning was intentionally skipped.

Run every discovered reviewer lens inline in this same session. `/review-code` never launches reviewers itself; `/review-changes` is the sole cross-agent review entry point.

For each reviewer, apply this prompt as a lens checklist:

```text
You are a code reviewer focusing on: [REVIEWER NAME]

This is a review-only task. Do not fix bugs or edit files. Identify issues and
propose follow-up work for the caller to record in Engram. Do not run quality
gates or call `engram`; inspect only.

## Your Review Instructions
[CONTENT OF THE REVIEWER .md FILE]

## Changes to Review
[STAGED AND UNSTAGED GIT DIFF]

## Changed Files
[CHANGED TRACKED FILE PATHS — read on demand for context]

## Untracked Files
[UNTRACKED FILE PATHS — inspect contents on demand]

## Project Context
Starfish is a Rust workspace for coroutine-driven, thread-per-core systems:
- `starfish-core`: lock-free collections and shared foundational utilities
- `starfish-reactor`: coroutine scheduler, synchronization, timers, and platform I/O
- `starfish-epoch`: custom epoch reclamation tied to reactor lifecycle
- `starfish-crossbeam`: collection variants using crossbeam epoch reclamation
- `starfish-tls`, `starfish-quic`, and `starfish-http`: protocol layers
- `starfish-storage` and `starfish-db`: storage engine and database composition

Concurrency, unsafe Rust, raw-pointer lifetime, memory ordering, linearizability,
shutdown behavior, and protocol interoperability are high-risk areas. Read
`CLAUDE.md`, `docs/ARCHITECTURE.md`, relevant crate docs, and Engram issue
references in code when deeper context is needed. Do not call `engram` from this
review command.

## Known Review Guidance
- Treat terminal reactor shutdown as application exit. Memory, file descriptors
  and OS handles retained only until exit are informational. Suggest a simple
  local cleanup when available. Do not require changes to ordinary I/O or
  introduce protocol-specific state into `IOOperation` for shutdown cleanup.
  Review submit-and-wait safety, shutdown hangs, and leaks during normal use,
  timeout or cancellation at their actual severity. See `starfish-reactor/docs/DESIGN.md` §4.
- Do not assume raw-pointer/TLS lifetime widening or `ExternalReactor<'static>`
  handles are accepted merely because older comments describe them as such;
  validate current safety and lifecycle invariants.
- Do not duplicate a known Engram finding in suggested follow-up work when the
  diff or code already names its issue. Report whether the change fixes,
  worsens, or leaves that issue unresolved.
- Platform-specific I/O must preserve Linux, macOS, and Windows behavior when
  the changed API claims cross-platform support.
- Do not flag untouched legacy code solely for style or size. Findings must be
  caused by, exposed by, or materially relevant to the reviewed changes.

## Output Format
Return a structured review:

### [REVIEWER NAME] Review

**Findings:**

For each issue:
- **[SEVERITY: Critical/High/Medium/Low/Note]** `file:line` — Description
  - Why it matters: [explanation]
  - Suggested fix direction: [if applicable; do not implement]

If no issues are found, say "No issues found."

**Summary:** [one or two sentences]
```

## Step 4: Consolidate

Merge all lens results into one review note:

```markdown
# Code Review — [date]

## Changes Reviewed
- [changed files]

## Actionable
[Findings grouped Critical → High → Medium → Low]

## Informational
[Notes that require no action]

## Reviewer Summaries
- **Correctness**: ...
- **Architecture**: ...
- **Safety**: ...
- **Documentation**: ...
- **Testing**: ...
```

Include every discovered lens, even if the configured set changes. Deduplicate overlapping findings and name all lenses that caught a merged issue.

Present the note directly to the user. Do not write it to a file.

## Step 5: Suggest tracker follow-ups

Do not run any Engram command. If the review identifies an actionable issue, test gap, resolved issue, or follow-up, include a `Suggested Engram updates` section describing what the caller or `/review-changes` parent should create, update, comment on, or close. Include the proposed crate epic, issue type, and priority for new work.

If the review is clean, say `No tracker follow-up suggested.` Do not claim Engram is up to date because `/review-code` does not inspect the tracker.
