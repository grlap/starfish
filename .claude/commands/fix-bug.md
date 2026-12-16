Fix a bug tracked in Engram.

Arguments: $ARGUMENTS (required: `<crate> <work-ref>`, for example `starfish-epoch <work-ref>`). If omitted, ask the user which crate and Engram issue to fix.

**IMPORTANT: NEVER perform Git commits, pushes, or remote tracker sync without explicit user approval.**

## Step 1: Resolve and inspect the issue

1. Check project readiness with `engram readiness --json`.
2. Run `engram work show <ref>` to inspect the issue.
3. Confirm the crate from its labels, parent, or crate epic prerequisites.
4. If the issue does not exist or is already closed, report that and stop.
5. Extract its priority, referenced files, code locations, description, and proposed fix.
6. Present a brief summary to the user.

## Step 2: Assess the bug

Read every referenced file and examine the surrounding code. Determine whether the bug is still valid and whether its priority is accurate.

- If valid, add a dated assessment with `engram work note <ref> "Reviewer assessment (YYYY-MM-DD): ..."`, then claim it using `engram work claim <ref>`.
- If it is a false positive, already fixed, or mis-prioritized, explain the evidence and ask the user whether to close, reprioritize, or proceed anyway.
- Record accepted priority changes with `engram work update <ref> --priority <0-4>` and the reasoning in a comment.

## Step 3: Implement the fix

1. Read all required surrounding code and documentation.
2. Follow existing project patterns.
3. Keep the fix minimal and focused.
4. If multiple solutions have materially different tradeoffs, ask the user before writing code.

If two or three other open issues share the same root cause or files, mention them and offer to handle them together. Do not silently broaden scope.

## Step 4: Verify

Run sequentially:

1. `cargo fmt --all`
2. `cargo clippy --all-targets`
3. `cargo nextest run`, or `cargo test` if nextest is unavailable

Run focused crate/test targets first when useful. Apply the lock-free reclamation validation gate from `CLAUDE.md` when relevant.

## Step 5: Review

Invoke `/review-code` and resolve Critical/High findings before continuing. Present Medium/Low findings to the user.

## Step 6: Close the issue

Before closure, move durable engineering rationale into the relevant `//!`, doc comments, or `// SAFETY:` comments. Then:

```bash
engram work done <ref> "Verified fix: <brief rationale>"
git status
```

Report the issue, files changed, validation performed, review result, and any related open issues. Engram is the only issue tracker; do not create or update parallel Markdown trackers.
