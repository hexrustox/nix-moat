---
name: find-low-value-tests
description: Find low-value tests in a given scope and report each candidate without changing files—what it proves, why it is low-value, and what removing it would give up.
disable-model-invocation: true
---

# Find Low-Value Tests

Finds tests whose maintenance cost exceeds what they protect and reports them in the conversation. This skill is read-only: no test, support code, or project file changes. Evidence for a finding is the test's claim and what existing tests or checks cover, never an induced failure from mutating a test or breaking production code.

## Low-value reasons

- **Vacuous or tautological** — asserts a constant or literal, has no meaningful assertion, or cannot fail on a product defect.
- **Duplicate or subsumed** — another test proves the same or stronger claim with equal or better diagnostics, including every guard and negative effect. Prefer keeping the test whose failure identifies the cause most directly.
- **Platform behavior** — verifies language, framework, or dependency behavior rather than the product's contract.
- **Implementation echo** — asserts private calls, mock call logs outside the seam, or copied internal constants instead of the outcome.
- **Trivial surface** — exercises a getter, constructor, data holder, or pass-through wiring with no branching or logic.
- **Low-value snapshot** — captures broad output whose failure does not identify a behavior worth the maintenance.

## Workflow

1. **Scope and rules.** Read project instructions and any test decisions governing the area. Use the tests, files, or concept the user named. Without a direction, let recent changes lead: tests around recently changed production and recently changed tests. Done when the scope is known.

2. **Inventory and classify.** For each test in scope, record its claim—condition, act and seam, expected outcome—and the assertions that evidence it. Check what else covers that claim: another test, a type checker, a compiler, or a framework guarantee. For a duplicate or subsumed candidate, verify the retained test covers every claim, guard, and negative effect with equal or stronger evidence; if it does not, keep the test or report the boundary instead of marking it covered. Mark each test either keep or a candidate with one reason above and one removal consequence: `Covered by <test or check>`, `No product-specific claim`, or `Would lose coverage of <claim> — no replacement`. Mark as `Speculative` any candidate where you cannot tell whether it protects a product behavior. Done when every test in scope is classified and every candidate has a claim, reason, and consequence.

3. **Report inline.** Present each candidate with `<file>:<line> — <test name>`, what it proves, why it is low-value, what removing it would give up, and confidence: `Strong`, `Worth exploring`, or `Speculative`. End with a **Top recommendation** phrased as advice—name the highest-priority candidate for review, leaving the decision to the user. Report only and stop. Done when every candidate is in the conversation, the report ends with a Top recommendation naming a candidate for review, and no file has changed.
