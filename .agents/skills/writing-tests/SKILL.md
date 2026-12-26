---
name: writing-tests
description: Given an already-chosen behavior and seam, write or repair the body of an individual test so its setup is visible, its assertions are diagnostic, and its execution is isolated. Use for the next test body in a TDD cycle, to improve or review a specific test body, or when an individual test is flaky, opaque, or its failure does not explain what went wrong.
---

# Writing Tests

Builds or repairs the body of one individual test after the behavior and seam are chosen. TDD supplies the red run; this skill makes the test body visible, diagnostic, and isolated. When asked to force a failed run by breaking production code or mutating the test, decline that part and name it as outside test-body work.

## Entry points

**Writing in a TDD cycle.** Turn the chosen behavior at the chosen seam into the next test body, ready for TDD to run.

**Repairing an existing test.** Repair the requested test body without changing what it claims to prove. If a repair requires changing the claimed behavior, seam, or mocking approach, or restructuring across tests—splitting, parameterizing, or reorganizing shared setup—stop and name that boundary. When only review of a test is requested, report findings and leave the test unchanged.

## Build the test body

1. **Name the claim.** Use the suite's established naming grammar; where none exists, use `<condition> <expected outcome>`. Write it in the project's vocabulary. Done when the name alone tells a reader what failed, even if production methods are later renamed.

2. **Arrange the world.** Prefer DAMP over DRY: inline what explains the claim and extract only incidental repetition. Create a fresh fixture and keep outcome-determining values visible and named in the test body. Keep the data minimal; use a literal when it is clearer than a builder, and keep one-off data local instead of adding a data framework. Move required but outcome-irrelevant fields such as IDs, names, or labels out of the main body into a small local helper, factory, or defaults. Helpers and builders may hide only incidental setup, never the act or the assertion. Assertions in arrange are precondition guards only; they still need the explicit failure message from step 4. Done when setup is visible: a reader can trace each input to the outcome without opening another file.

3. **Act once.** Make one call exercise the behavior. When the sequence itself is the claim, mark it with an explicit comment in the test body that names the sequence as one workflow, so a reader sees the steps as one marked act rather than unrelated calls. Assert between steps only when the intermediate state is part of that claim. Done when the act is obvious without reading a helper.

4. **Assert with evidence.** Assert the chosen outcome with the framework's assertion or matcher. The assertion distinguishes the right outcome from a plausible wrong one. Every assertion—including precondition guards—must pass a single explicit failure message through the framework's message argument or assertion helper. The message reports the outcome-determining input, the expected value, and the actual value, for example `input: <input>; expected: <expected>; actual: <actual>`. A bare equality assertion is incomplete even when the framework prints expected and actual on failure; framework-generated diffs and values are supporting output, not a replacement for that message.

Setup must reach the assertion: when obtaining or traversing the result can raise or yield a missing value, guard that access or assert existence with its own explicit message naming the relevant input so a defect fails diagnostically instead of incidentally before the outcome is checked.

Multiple assertions may describe facets of one outcome: group them so one failure does not hide another, and split assertions that would send fixes to different places. On an error path, assert the error's identifying properties and any effect that must not occur. When an assertion observes a test double, assert the resulting state or outcome through the seam; assert call count or order only when that interaction is the claim.

Done when assertions are diagnostic: an incorrect result reaches the assertion and fails there with an explicit message explaining the input, expected value, and actual value.

5. **Control what varies.** Create or inject clocks, random generators, external services, files, and concurrency. Await the condition or advance controlled time rather than sleeping. Isolate mutable state and clean up in teardown even after failure. Treat intermittent failure as a defect: find the shared state, timing, or contention cause; retries and sleeps mask it. Done when execution is isolated: the test does not depend on another test, run order, wall-clock timing, or leftover state.

## Repair an existing test

Read the test's claim, then repair only the construction that obscures or destabilizes it. Preserve the expected outcome; changing it belongs to the work that chose the behavior.

| Symptom | Repair |
| --- | --- |
| The name describes a method or scenario without an outcome. | Apply step 1. |
| The outcome depends on data hidden in a fixture, global, file, or helper. | Apply step 2. |
| The body branches or loops around the behavior. | Rewrite it as straight-line setup, act, and assertions for its one named claim. Splitting it into multiple tests or parameterized rows is a boundary, not a repair. |
| The failure says only that an assertion failed, omits the input, relies on framework-default output instead of an explicit message, or accepts many values. | Apply step 4. |
| The test passes alone but fails in the suite, or relies on a sleep or the clock. | Apply step 5. |
| A snapshot is regenerated until green. | Read the diff, keep the snapshot small and deterministic, and assert important properties directly. |

On a review-only request, lead with `**Verdict:** pass | revise` and `**Claim:** <one sentence>`. Pass means every step's completion criterion holds for the test; otherwise revise. Report each finding as `<file>:<line> — <defect>. <effect on diagnosis or reliability>. <repair>.` Leave the test unchanged. When the right repair depends on unverified behavior, name the evidence that would settle it and stop at the report.

## Done

Done when each step's criterion above holds for the test and it is ready to pass once the claimed behavior is implemented—not against an unimplemented or contradictory production fixture, and with production code unchanged. Any needed change to behavior, seam, mocking approach, or cross-test structure is reported outside this skill.
