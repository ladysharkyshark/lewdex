# CLAUDE.md

Rules for Claude working in this repository.

## Code Reuse vs. Abstraction
- **Before writing new logic, check for existing helpers, components, or patterns.** Reuse existing project code instead of reimplementing the same behavior locally.
- **Don't create speculative or premature abstractions.** A small amount of local duplication is fine and often better for locality of behavior—prefer keeping code inline unless the logic is complex or genuinely shared across 3+ distinct call sites (the Rule of Three).
- **Avoid trivial wrappers.** Don't extract 1–2 line helpers or single-use abstractions that force readers to jump between files just to understand straightforward control flow.
