---
name: replace-library
description: Find and compare libraries to replace an in-house implementation or an existing dependency, then recommend whether to switch, keep the current option, or spike first.
disable-model-invocation: true
---

# Replace Library

Finds a library to replace an in-house implementation or an existing dependency. The current option stays in the comparison, so keeping it is a valid outcome when no replacement clears the gates or transition cost outweighs the benefit. Report a recommendation inline; changing code, manifests, or lockfiles is outside this skill.

## Workflow

1. **Establish the baseline and replacement goal.** Identify the branch and reconstruct the current option from the repository. For an in-house implementation, record its behavior contract from code, tests, and callers: capabilities, edge cases, inputs and outputs, constraints, and ownership cost. For an existing library, record its actually used surface, how it is integrated, and the concrete reason to replace it—unsatisfied requirement, unsupported platform, security, license, maintenance risk, performance, cost, or lock-in. Read the manifest, lockfile, and usage sites rather than only the library's advertised feature set. Done when the behavior or used surface that must survive, the constraints on a replacement, and the reason to replace are explicit.

2. **Set gates and weights first.** Choose disqualifying gates and scored axes from [evaluation axes](references/evaluation-axes.md) before searching. Weight the scored axes for this decision, giving each weight a one-line reason; preserving critical behavior or reducing maintenance risk raises those axes, while a low-friction replacement favors migration effort and transition cost. Done when gates and weighted axes are written down.

3. **Enumerate candidates.** Include the current option and credible replacement libraries: search package registries, ecosystem standards, and the repository for existing internal or transitive libraries. Keep every candidate that could plausibly clear the gates, including at least two replacement candidates when they exist. Done when each candidate names its concrete source or version and the current option is included as the baseline.

4. **Gather evidence from primary sources.** Read docs, source, release notes, changelogs, issue activity, advisories, licenses, and dependency trees. Check fit against the used surface and inspect what migrating from the current option requires: API mapping, behavior differences, data compatibility, and rollback. Distinguish verified facts from inference and unknowns. Done when every gate has evidence or an explicit unknown, and no score rests on popularity alone.

5. **Evaluate gates, then axes.** Apply gates to every candidate, including the current option. Replacement candidates fail on missing must-have behavior or parity, license or platform mismatch, security red flags, maintenance risk, or infeasible migration; the current option fails when its gate problems are the reason to replace it. Reject failures before scoring survivors. On survivors, rate each weighted axis with its evidence and compare total cost of ownership over the expected lifespan: keeping the current option includes its ongoing upkeep, incidents, and blocked capabilities; replacing includes migration, integration, learning, dual-running or cutover, upgrades, breaking changes, operational burden, and patching or forking. Include rollback and exit cost. If a deciding requirement cannot be verified from primary sources, record it as an unknown rather than scoring around it. Done when every survivor has an evidence-backed rating and cost rationale, and every gate failure and unknown is listed.

6. **Decide and report inline.** Recommend replacing with a candidate when it clears the gates and its transition plus lifespan cost and risk beat keeping the current option. Recommend keeping the current option when no candidate clears the gates or the replacement's cost and risk exceed its benefit. When the winner's lead is inside the evidence noise, say so; when an unknown could change the winner, recommend a bounded spike that names the question it must answer. Done when the report answers:

   - **Recommendation:** replace with `<candidate>`, keep the current option, or spike first.
   - **Baseline and replacement goal:** which branch applies, the behavior or used surface that must survive, and the concrete reason to replace.
   - **Requirements and constraints:** the must-have requirements, hard constraints, and decision weights the recommendation applies.
   - **Why:** the decisive requirement, gate, or cost evidence in two or three sentences.
   - **Runner-up:** the closest option and what would make it win.
   - **Comparison:** candidates with gate result, behavior parity or migration deltas, and decisive evidence.
   - **Cost:** total cost of ownership over the expected lifespan—keeping the current option versus migration plus ongoing cost—and rollback or exit cost.
   - **Risks and mitigations:** including a rollback or exit path when replacing.
   - **Revisit when:** requirements, usage, scale, maintenance, or constraints change enough to reverse the decision.

Report the recommendation inline. Leave the repository, dependency manifest, and lockfile unchanged.
