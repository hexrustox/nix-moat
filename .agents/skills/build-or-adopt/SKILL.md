---
name: build-or-adopt
description: Decide whether to implement a capability in-house or adopt an existing library, platform feature, or internal implementation, choose among candidate libraries, or review an existing build-vs-adopt or library-selection decision.
---

# Build or Adopt

Turns a capability need into an inline recommendation: build in-house or adopt an existing option, and which one. Gates reject candidates before weighted axes choose among survivors. Recommendations rest on primary-source evidence and total cost of ownership, not popularity.

## Workflow

1. **Frame the need.** State the capability, must-have versus nice-to-have requirements, hard constraints (license, platform, compliance, performance, timeline, team capacity), expected lifespan, customization needs, and whether the capability is a core differentiator or commodity. Done when every requirement is tagged and every constraint that can disqualify an option is named.

2. **Set gates and weights first.** Choose the disqualifying gates and scored axes from [evaluation axes](references/evaluation-axes.md) before searching for candidates. Weight the scored axes for this decision, giving each weight a one-line reason; a core differentiator raises strategic fit and control, while a commodity favors maintenance and adoption cost. Done when gates and weighted axes are written down.

3. **Enumerate candidates.** List the in-house build, existing internal implementations, platform or standard-library features, and credible third-party libraries. Search package registries, ecosystem standards, and the current repository; keep every option that could plausibly clear the gates and include at least two adopt candidates when they exist. Done when each candidate names its concrete source or version.

4. **Gather evidence from primary sources.** Read docs, source, release notes, changelogs, issue activity, advisories, licenses, and dependency trees. Distinguish verified facts from inference and unknowns. Done when every gate has evidence or an explicit unknown, and no score rests on popularity alone.

5. **Evaluate gates, then axes.** Gates apply to every option; a build can fail on delivery or ownership capacity, and an adopt candidate on fit, license, platform, security, or viability. Reject failures before scoring survivors. On survivors, rate each weighted axis with its evidence and compare total cost of ownership over the expected lifespan: build cost includes design, implementation, tests, docs, upkeep, and on-call; adopt cost includes integration, learning, upgrades, breaking changes, operational burden, and patching or forking. Include lock-in and exit cost. If a deciding requirement cannot be verified from primary sources, record it as an unknown rather than scoring around it. Done when every survivor has an evidence-backed axis rating and TCO rationale, and every gate failure and unknown is listed.

6. **Decide and report inline.** Recommend adopting when a candidate clears the gates and its TCO and risk beat building over the expected lifespan. Recommend building when no candidate clears the gates, the capability is a core differentiator needing deep control, or adoption TCO and exit risk exceed building. When a surviving candidate's lead is inside the evidence noise, say so; when an unknown could change the winner, recommend a bounded spike that names the question it must answer. Done when the report answers:

   - **Recommendation:** build, adopt `<candidate>`, or spike first.
   - **Requirements and constraints:** the must-have requirements, hard constraints, and decision weights the recommendation applies.
   - **Why:** the decisive requirement, gate, or TCO evidence in two or three sentences.
   - **Runner-up:** the closest option and what would make it win.
   - **Comparison:** candidates with gate result and decisive evidence.
   - **Cost:** total cost of ownership over the expected lifespan (upfront build or integration effort plus ongoing maintenance, upgrades, and operational burden) and exit cost.
   - **Risks and mitigations:** including an exit path when adopting.
   - **Revisit when:** requirements, scale, maintenance, or constraints change enough to reverse the decision.

Reviewing an existing decision follows the same workflow: treat the current choice as a candidate, reconstruct omitted requirements, gates, and weights from the code and decision record, and report which evidence supports or contradicts it. Report the review inline; do not rewrite the decision or write a decision record.
