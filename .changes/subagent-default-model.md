### Fixed

- Honored the `subagentDefaultModel` setting when spawning subagents without an explicit `model=` in both daemon and standalone print mode, while preserving explicit `model=` overrides, `decisionModel` precedence, refinement child inheritance, and `allowedModels` enforcement.
