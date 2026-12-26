# Evaluation Axes

Reference for choosing gates and weights. Apply gates first; a gate failure disqualifies a candidate regardless of its scores.

## Gates

- **Must-have fit.** Every must-have behavior or constraint is satisfied without forking or fighting the option. Evidence: a requirement-by-requirement checklist against docs and source. Warning: a must-have lives only on a roadmap or needs patches to the option's core.
- **License and compliance fit.** The license and usage terms match the project's distribution, hosting, and organizational constraints, including transitive dependencies. Evidence: package metadata, license files, dependency tree. Warning: unknown, custom, or conflicting licenses; flag these for legal review rather than deciding them.
- **Platform and runtime fit.** Supported operating systems, architectures, language and framework versions, runtime limits, and build tooling match the project. Evidence: support matrix and build requirements. Warning: compatibility depends on unreleased versions or unsupported platforms.
- **Security red flags.** No unpatched critical advisories, unsafe defaults, or obvious supply-chain exposure. Evidence: advisory history, security policy, dependency count and provenance, maintainer access. Warning: unresolved critical reports, single maintainer with no succession, abandoned security contact. This gate is a screen, not an audit.
- **Maintenance viability.** The option has active ownership sufficient for the expected lifespan. Evidence: release cadence, commit and issue response, security policy, number of maintainers, backing or governance. Warning: abandoned repositories, stale releases, unanswered security or compatibility issues.
- **Delivery and ownership capacity.** For a build, the team can deliver and own the capability for its expected lifespan. Evidence: realistic effort against timeline, staffing, and on-call capacity. Warning: a build plan that assumes sustained attention no one is assigned to.

## Scored axes

Rate each axis using the evidence named; weight it according to the decision.

- **Capability and semantic fit.** Coverage of required behavior and edge cases, alignment with domain semantics, and extension points where customization is needed. Evidence: feature checklist, source review, documented limitations and open issues. Warning: near-complete fit that still requires patching core behavior.
- **Integration effort.** Code, configuration, and learning needed to adopt and operate it, plus API ergonomics and fit with the existing stack. Evidence: quickstart, API surface, migration or integration guides, existing internal usage. Warning: an adapter or fork is needed just to make it usable.
- **Performance and resource fit.** Throughput, latency, memory, binary size, and scaling behavior at the project's expected load. Evidence: benchmarks matching the workload or architecture, or a measurement plan when data is missing. Warning: vendor-only benchmarks or no data near expected scale.
- **Maintenance health and longevity.** Release discipline, versioning and deprecation policy, issue responsiveness, governance, backing, and adoption base. Evidence: release history, changelog, issue tracker activity, governance and funding. Warning: stars or downloads cited without maintenance signals, stale releases, or a single-point maintainer.
- **Security posture.** Advisory history and response speed, secure defaults, dependency hygiene, disclosure process, and supply-chain provenance. Evidence: advisories, dependency tree, security policy, source review. Warning: slow fixes to prior critical issues or sprawling transitive dependencies.
- **Total cost of ownership.** Cost across the expected lifespan for building versus adopting. Build: design, implementation, tests, documentation, ongoing upkeep, and on-call. Adopt: integration, learning, upgrades, breaking changes, operational burden, and patching or forking. Evidence: effort estimates with assumptions, upgrade and migration history. Warning: comparing only initial implementation effort.
- **Lock-in and exit cost.** Portability of data and APIs, whether the option can sit behind a seam, availability of alternatives, fork feasibility, and vendor or ecosystem influence. Evidence: API surface, data formats, standards adherence, license and governance. Warning: pervasive direct calls, proprietary formats, or a single source with no viable alternative.
- **Strategic fit.** Whether the capability is a core differentiator or commodity, the need for control or customization, roadmap alignment, and compliance or competitive implications. Evidence: product and architecture strategy, customization roadmap. Warning: building a commodity or adopting a differentiator.
- **Team and ecosystem fit.** Team familiarity, existing stack conventions, hiring and support availability, documentation, and community. Evidence: current usage in the repository, team skills, internal standards. Warning: introducing an unfamiliar stack for a non-differentiating capability with no clear owner.
